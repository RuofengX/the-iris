// 会话流：模型直接输出的正文永久展开；思考与工具组成「过程分段」，
// 仅在当前正在运行的过程分段临时展开流式呈现，分段结束（正文开始或回合完成）立刻折叠。

import {
  CheckIcon,
  ChevronDownIcon,
  ChevronRightIcon,
  CopyIcon,
  ShieldAlertIcon,
  SquareTerminalIcon,
  XIcon,
} from "lucide-react"
import {
  Conversation as ConversationRoot,
  ConversationContent,
  ConversationEmptyState,
  ConversationScrollButton,
} from "@/components/ai-elements/conversation"
import {
  Message,
  MessageAction,
  MessageActions,
  MessageContent,
  MessageResponse,
} from "@/components/ai-elements/message"
import { Suggestion } from "@/components/ai-elements/suggestion"
import {
  Tool,
  ToolContent,
  ToolHeader,
  ToolInput,
  ToolOutput,
} from "@/components/ai-elements/tool"
import { Button } from "@/components/ui/button"
import {
  buildTurnSegments,
  hasPendingApprovalIn,
  isReasoningTempOpen,
  segmentRenderBlocks,
  isSegmentLive,
  summarizeProcessSegment,
  type ProcessItem,
} from "@/lib/process-segments"
import { formatToolCommand, isToolRunning } from "@/lib/tool-terminal"
import { cn } from "@/lib/utils"
import type { Decision, ToolPart, UiMessage } from "@/lib/types"
import { LayoutGroup, motion } from "motion/react"
import { useState } from "react"

// 布局过渡统一用纯 tween 缓出（非 spring），平滑滑到位、无回弹。
const GRID_LAYOUT_TRANSITION = { type: "tween" as const, duration: 0.26, ease: [0.2, 0, 0, 1] as const }

const SUGGESTIONS = [
  "看一下沙箱里的文件",
  "新建一个沙箱干活",
  "帮我查一下技能",
  "总结一下我们这个对话",
]

export type ChatConversationProps = {
  messages: UiMessage[]
  onSuggestion: (text: string) => void
  onApproval: (tool: ToolPart, decision: Decision) => Promise<void>
}

export function ChatConversation({
  messages,
  onSuggestion,
  onApproval,
}: ChatConversationProps) {
  const empty = messages.length === 0

  return (
    <ConversationRoot className="iris-conversation min-h-0 flex-1 overflow-x-clip bg-transparent">
      <ConversationContent className="app-column-inner min-h-full gap-4 bg-transparent py-5">
        {empty ? (
          <ConversationEmptyState className="min-h-full">
            <div className="flex flex-col items-center gap-3">
              <SquareTerminalIcon className="size-5 text-muted-foreground" strokeWidth={1.5} />
              <h3 className="font-medium text-sm">说点什么开始</h3>
              <div className="mt-2 flex max-w-lg flex-wrap justify-center gap-2">
                {SUGGESTIONS.map((text) => (
                  <Suggestion
                    key={text}
                    onClick={onSuggestion}
                    suggestion={text}
                  />
                ))}
              </div>
            </div>
          </ConversationEmptyState>
        ) : (
          messages.map((message) => (
            <MessageView
              key={message.id}
              message={message}
              onApproval={onApproval}
            />
          ))
        )}
      </ConversationContent>
      <ConversationScrollButton />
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
          className="whitespace-pre-wrap rounded-[6px] px-3 py-2 text-[13px]"
          data-ambient-guard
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
  const segments = buildTurnSegments(message.parts)

  return (
    <Message from="assistant" className="max-w-full">
      <MessageContent
        className="w-full gap-3 overflow-visible text-[13px] leading-relaxed"
        data-ambient-guard
      >
        {segments.map((seg) =>
          seg.kind === "text" ? (
            // 模型直接输出的正文：永远直接展示，不折叠。
            <MessageResponse key={seg.key} className="mb-0 text-[13px] leading-relaxed">
              {seg.part.text}
            </MessageResponse>
          ) : (
            <ProcessSegmentView
              key={seg.key}
              items={seg.items}
              live={isSegmentLive(seg, segments, streaming)}
              onApproval={onApproval}
            />
          )
        )}

        {streaming && message.parts.length === 0 && !message.error && (
          <p className="text-muted-foreground text-xs">正在思考…</p>
        )}

        {message.error && (
          <div className="rounded-[5px] border border-destructive/40 bg-destructive/10 px-3 py-2 text-destructive text-xs">
            {message.error}
          </div>
        )}

        {!streaming && hasContent && text.trim().length > 0 && (
          <MessageActions>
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
  const hasApproval = hasPendingApprovalIn(items)
  const [open, setOpen] = useState(live)
  const [prevLive, setPrevLive] = useState(live)
  // 渲染期同步：分段一结束（正文出现或回合完成），open 在浏览器绘制前直接切为折叠，A→B 零中间帧。
  if (prevLive !== live) {
    setPrevLive(live)
    setOpen(live)
  }

  const isOpen = hasApproval || open
  const summary = summarizeProcessSegment(items)

  return (
    <div className="process-segment w-full" data-live={live ? "true" : "false"} data-open={isOpen ? "true" : "false"}>
      <button
        type="button"
        aria-expanded={isOpen}
        onClick={() => setOpen((value) => !value)}
        className="group flex items-center py-1 text-left text-[12.5px] leading-5 text-muted-foreground outline-none transition-colors hover:text-foreground focus-visible:text-foreground"
      >
        <span>{summary}</span>
        {isOpen ? (
          <ChevronDownIcon className="ml-1 size-3 shrink-0 text-muted-foreground/70 group-hover:text-foreground" strokeWidth={1.5} />
        ) : (
          <ChevronRightIcon className="ml-1 size-3 shrink-0 text-muted-foreground/70 group-hover:text-foreground" strokeWidth={1.5} />
        )}
        {live && <span className="ml-2 text-muted-foreground/75">进行中</span>}
      </button>

      {isOpen && (
        <div className="mt-1 mb-2 flex flex-col gap-2 pl-1.5">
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
                  style={{ gridTemplateColumns: "repeat(auto-fit, minmax(164px, 1fr))" }}
                >
                  {block.tools.map((toolPart) => (
                    <ToolPartView key={toolPart.id} part={toolPart} onApproval={onApproval} inGrid />
                  ))}
                </div>
              </LayoutGroup>
            )
          )}
        </div>
      )}
    </div>
  )
}

function ProcessReasoningItem({ text, tempOpen }: { text: string; tempOpen: boolean }) {
  const [open, setOpen] = useState(tempOpen)
  const [prevTempOpen, setPrevTempOpen] = useState(tempOpen)
  // 思考不再流式输出（下一片段到来或分段结束）时立刻收起。
  if (prevTempOpen !== tempOpen) {
    setPrevTempOpen(tempOpen)
    setOpen(tempOpen)
  }

  return (
    <div className="w-full">
      <button
        type="button"
        aria-expanded={open}
        onClick={() => setOpen((value) => !value)}
        className="group flex items-center py-1 text-left text-xs text-muted-foreground/90 outline-none transition-colors hover:text-foreground"
      >
        <span>{tempOpen ? "正在思考…" : "思考过程"}</span>
        {open ? (
          <ChevronDownIcon className="ml-1 size-3 shrink-0 text-muted-foreground/60" strokeWidth={1.5} />
        ) : (
          <ChevronRightIcon className="ml-1 size-3 shrink-0 text-muted-foreground/60" strokeWidth={1.5} />
        )}
      </button>
      {open && (
        <div className="pt-0.5 pb-1 pl-4 whitespace-pre-wrap text-[12.5px] leading-relaxed text-muted-foreground/90">
          {text}
        </div>
      )}
    </div>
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
    } finally {
      setSubmitting(null)
    }
  }

  const card = (
    <Tool
      active={running}
      open={userPinned}
      onOpenChange={(next) => setUserPinned(next)}
      data-compact={compact ? "true" : "false"}
    >
      <ToolHeader
        args={command.args}
        canExpand={!pending}
        command={command.bin}
        errorText={part.errorText}
        state={part.state}
        tag={command.tag}
        title={command.fullCommand}
      />

      {pending ? (
        <ApprovalGate
          part={part}
          submitting={submitting}
          onChoose={(decision) => void choose(decision)}
        />
      ) : userPinned ? (
        <ToolContent>
          <div className="border-t border-border/50 pt-1">
            <ToolOutput expanded toolPart={part} />
            <ToolInput input={part.input} toolName={part.name} />
          </div>
        </ToolContent>
      ) : (
        <div
          onClick={() => {
            if (window.getSelection()?.toString()) return
            setUserPinned(true)
          }}
          title="点击展开查看完整内容"
        >
          <ToolOutput expanded={false} toolPart={part} />
        </div>
      )}
    </Tool>
  )

  if (!inGrid) return card

  return (
    <motion.div
      layout
      transition={{ layout: GRID_LAYOUT_TRANSITION, duration: GRID_LAYOUT_TRANSITION.duration, ease: GRID_LAYOUT_TRANSITION.ease }}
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
  const preview = inputPreview(part.input)
  const busy = submitting !== null
  return (
    <div className="border-t border-border/60">
      <div className="flex min-h-[34px] flex-wrap items-center justify-between gap-2 px-2.5 py-1.5">
        <span className="flex min-w-0 items-center gap-1.5 text-[11px] text-foreground/85">
          <ShieldAlertIcon className="size-3.5 shrink-0 text-muted-foreground" strokeWidth={1.5} />
          <span className="shrink-0 font-medium">需要审批</span>
          {preview ? (
            <span className="max-w-[220px] truncate font-mono text-[10.5px] text-muted-foreground" title={preview}>
              {preview}
            </span>
          ) : null}
        </span>
        <div className="flex shrink-0 items-center gap-1.5">
          <Button
            type="button"
            size="xs"
            variant="outline"
            disabled={busy}
            onClick={() => onChoose("once")}
            className="h-6 rounded-[4px] px-2 text-[11px]"
          >
            <CheckIcon className="size-3" strokeWidth={1.6} />
            {submitting === "once" ? "提交中" : "允许一次"}
          </Button>
          <Button
            type="button"
            size="xs"
            variant="outline"
            disabled={busy}
            onClick={() => onChoose("session")}
            className="h-6 rounded-[4px] px-2 text-[11px]"
          >
            本会话允许
          </Button>
          <Button
            type="button"
            size="xs"
            variant="ghost"
            disabled={busy}
            onClick={() => onChoose("deny")}
            className="h-6 rounded-[4px] px-2 text-[11px] text-muted-foreground hover:text-foreground"
          >
            <XIcon className="size-3" strokeWidth={1.6} />
            {submitting === "deny" ? "提交中" : "拒绝"}
          </Button>
        </div>
      </div>
    </div>
  )
}

function inputPreview(input: unknown): string {
  if (input === null || input === undefined) return ""
  try {
    return typeof input === "string" ? input : JSON.stringify(input)
  } catch {
    return ""
  }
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
    >
      {copied ? (
        <CheckIcon className={cn("size-3.5")} strokeWidth={1.6} />
      ) : (
        <CopyIcon className={cn("size-3.5")} strokeWidth={1.5} />
      )}
    </MessageAction>
  )
}
