// 会话流：消息、思考块、工具卡片、审批卡片，以及空态建议胶囊。

import {
  CheckIcon,
  CopyIcon,
  MessageSquareIcon,
  ShieldAlertIcon,
} from "lucide-react"
import { useState } from "react"
import {
  Confirmation,
  ConfirmationAccepted,
  ConfirmationAction,
  ConfirmationActions,
  ConfirmationRejected,
  ConfirmationRequest,
  ConfirmationTitle,
} from "@/components/ai-elements/confirmation"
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
import {
  Reasoning,
  ReasoningContent,
  ReasoningTrigger,
} from "@/components/ai-elements/reasoning"
import { Suggestion } from "@/components/ai-elements/suggestion"
import {
  Tool,
  ToolContent,
  ToolHeader,
  ToolInput,
  ToolOutput,
} from "@/components/ai-elements/tool"
import { cn } from "@/lib/utils"
import type { Decision, MessagePart, ToolPart, UiMessage } from "@/lib/types"

const SUGGESTIONS = [
  "看一下沙箱里的文件",
  "新建一个沙箱干活",
  "帮我查一下技能",
  "总结一下我们这个对话",
]

export type ChatConversationProps = {
  messages: UiMessage[]
  showReasoning: boolean
  onSuggestion: (text: string) => void
  onApproval: (tool: ToolPart, decision: Decision) => void
}

export function ChatConversation({
  messages,
  showReasoning,
  onSuggestion,
  onApproval,
}: ChatConversationProps) {
  const empty = messages.length === 0

  return (
    <ConversationRoot className="min-h-0 flex-1">
      <ConversationContent className="mx-auto min-h-full w-full max-w-[760px] gap-6 px-4 py-6">
        {empty ? (
          <ConversationEmptyState className="min-h-full">
            <div className="flex flex-col items-center gap-3">
              <MessageSquareIcon className="size-6 text-muted-foreground" />
              <h3 className="font-medium text-sm">说点什么开始</h3>
              <p className="text-muted-foreground text-sm">
                只有一个会话，没有侧边栏和导航。
              </p>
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
              showReasoning={showReasoning}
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
  showReasoning,
}: {
  message: UiMessage
  onApproval: (tool: ToolPart, decision: Decision) => void
  showReasoning: boolean
}) {
  const from = message.role
  const streaming = Boolean(message.streaming)

  if (from === "user") {
    const text = message.parts
      .map((part) => (part.type === "text" ? part.text : ""))
      .join("")
    return (
      <Message from="user">
        <MessageContent className="whitespace-pre-wrap">{text}</MessageContent>
      </Message>
    )
  }

  const text = message.parts
    .map((part) => (part.type === "text" ? part.text : ""))
    .join("")
  const hasContent = message.parts.length > 0 || Boolean(message.error)

  return (
    <Message from="assistant">
      <MessageContent className="w-full gap-1">
        {message.parts.map((part, index) => (
          <PartView
            key={partKey(part, index)}
            onApproval={onApproval}
            part={part}
            showReasoning={showReasoning}
            streaming={streaming}
          />
        ))}

        {streaming && message.parts.length === 0 && !message.error && (
          <p className="text-muted-foreground text-sm">思考中…</p>
        )}

        {message.error && (
          <div className="my-1 rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-destructive text-sm">
            {message.error}
          </div>
        )}

        {!streaming && hasContent && text.length > 0 && (
          <MessageActions>
            <CopyAction text={text} />
          </MessageActions>
        )}
      </MessageContent>
    </Message>
  )
}

function partKey(part: MessagePart, index: number): string {
  if (part.type === "tool") return `tool-${part.id}`
  return `${part.type}-${index}`
}

function PartView({
  part,
  streaming,
  showReasoning,
  onApproval,
}: {
  part: MessagePart
  streaming: boolean
  showReasoning: boolean
  onApproval: (tool: ToolPart, decision: Decision) => void
}) {
  if (part.type === "reasoning") {
    // 思考过程可选展示：关掉后整块不渲染（顶栏的脑子按钮切换）。
    if (!showReasoning) {
      return null
    }
    return (
      <Reasoning className="mb-2" isStreaming={streaming}>
        <ReasoningTrigger />
        <ReasoningContent>{part.text}</ReasoningContent>
      </Reasoning>
    )
  }

  if (part.type === "tool") {
    return <ToolPartView onApproval={onApproval} part={part} />
  }

  return <MessageResponse className="mb-2">{part.text}</MessageResponse>
}

function confirmationState(part: ToolPart) {
  // 审批已定案就固定为 approval-responded，不随 tool 事件回流丢失已允许 / 已拒绝文案。
  return part.approval?.decision
    ? ("approval-responded" as const)
    : ("approval-requested" as const)
}

function ToolPartView({
  part,
  onApproval,
}: {
  part: ToolPart
  onApproval: (tool: ToolPart, decision: Decision) => void
}) {
  const decision = part.approval?.decision
  const pending = Boolean(part.approval) && !decision && part.state === "approval-requested"
  const resolved = decision !== undefined
  const showConfirmation = Boolean(part.approval) && (pending || resolved)
  const confirmation = showConfirmation ? confirmationState(part) : null
  const approvalProp = part.approval
    ? decision === undefined
      ? { id: part.approval.id }
      : { id: part.approval.id, approved: decision !== "deny" }
    : undefined

  return (
    <div className="mb-2">
      <Tool defaultOpen={part.state === "approval-requested"}>
        <ToolHeader
          state={part.state}
          title={part.name}
          type={`tool-${part.name}`}
        />
        <ToolContent>
          <ToolInput input={part.input} />
          <ToolOutput errorText={part.errorText} output={part.output} />
        </ToolContent>
      </Tool>

      {part.approval && confirmation && approvalProp && showConfirmation && (
        <Confirmation
          approval={approvalProp}
          className="mt-2"
          state={confirmation}
        >
          <ConfirmationTitle>
            <span className="flex items-center gap-1.5 font-medium">
              <ShieldAlertIcon className="size-3.5" />
              需要审批：{part.name}
            </span>
          </ConfirmationTitle>

          <ConfirmationRequest>
            <div className="space-y-2 text-muted-foreground text-xs">
              <p>这个工具会访问本机，确认后才会执行。</p>
              <pre className="max-h-40 overflow-auto rounded-md bg-muted/60 p-2 font-mono text-[11px] text-foreground">
                {JSON.stringify(part.input ?? {}, null, 2)}
              </pre>
            </div>
          </ConfirmationRequest>

          <ConfirmationAccepted>
            <span className="text-emerald-600 text-xs dark:text-emerald-400">
              已允许{decision === "session" ? "（本会话）" : "（一次）"}。
            </span>
          </ConfirmationAccepted>

          <ConfirmationRejected>
            <span className="text-destructive text-xs">已拒绝。</span>
          </ConfirmationRejected>

          <ConfirmationActions>
            <ConfirmationAction
              onClick={() => onApproval(part, "once")}
              variant="outline"
            >
              允许一次
            </ConfirmationAction>
            <ConfirmationAction
              onClick={() => onApproval(part, "session")}
              variant="secondary"
            >
              本会话始终允许
            </ConfirmationAction>
            <ConfirmationAction
              onClick={() => onApproval(part, "deny")}
              variant="destructive"
            >
              拒绝
            </ConfirmationAction>
          </ConfirmationActions>
        </Confirmation>
      )}
    </div>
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
    >
      {copied ? (
        <CheckIcon className={cn("size-3.5")} />
      ) : (
        <CopyIcon className="size-3.5" />
      )}
    </MessageAction>
  )
}
