// 任务段（折叠块）原文详情弹窗：文档式阅读布局（轻量元信息 + 默认收起的摘要 + Markdown 原文流）。
// 侧栏与统一底层会话视图（副窗口 / 内嵌子会话）共用，避免两处各写一份文字墙弹窗。

import { useEffect, useState } from "react"
import { ChevronDownIcon } from "@/components/icons"
import { MessageResponse } from "@/components/ai-elements/message"
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { cn } from "@/lib/utils"
import type { CompactBlockInfo } from "@/lib/types"

export type TaskBlockDetailMessage = { id: string; role: string; text: string }

export type TaskBlockDetailDialogProps = {
  block: CompactBlockInfo | null
  loading: boolean
  error: string | null
  messages: TaskBlockDetailMessage[]
  onOpenChange: (open: boolean) => void
}

function formatChars(chars: number): string {
  if (!Number.isFinite(chars) || chars <= 0) return "0"
  return Math.round(chars).toLocaleString("zh-CN")
}

export function TaskBlockDetailDialog({
  block,
  loading,
  error,
  messages,
  onOpenChange,
}: TaskBlockDetailDialogProps) {
  const [summaryOpen, setSummaryOpen] = useState(false)
  const summaryText = block?.summary?.trim() || ""
  const topicText = block?.topic?.trim() || block?.block_id || "任务段详情"

  useEffect(() => {
    setSummaryOpen(false)
  }, [block?.block_id])

  return (
    <Dialog
      open={block !== null}
      onOpenChange={(next) => {
        if (!next) onOpenChange(false)
      }}
    >
      <DialogContent className="flex max-h-[82dvh] flex-col gap-0 overflow-hidden p-0 sm:max-w-[720px]">
        <DialogHeader className="shrink-0 gap-1 border-b border-border/40 px-6 pt-5 pb-3 pr-12 text-left">
          <DialogTitle className="line-clamp-2 wrap-anywhere text-base font-semibold leading-6 text-foreground">
            {topicText}
          </DialogTitle>
          {block && (
            <p className="text-xs leading-5 text-muted-foreground">
              {`任务段 ${block.tier} · 折叠约 ${formatChars(block.folded_chars)} 字 · 原文 ${messages.length} 条`}
            </p>
          )}
          <DialogDescription className="sr-only">
            {`${block?.tier ?? ""} 折叠块详情，包含可展开的折叠摘要与原文消息列表`}
          </DialogDescription>
        </DialogHeader>

        {summaryText && (
          <Collapsible
            open={summaryOpen}
            onOpenChange={setSummaryOpen}
            className="shrink-0 border-b border-border/40 px-6"
          >
            <CollapsibleTrigger
              type="button"
              className="flex w-full items-center gap-1.5 py-2.5 text-left text-xs font-normal text-muted-foreground transition-colors hover:text-foreground focus-visible:text-foreground focus-visible:outline-none"
            >
              <ChevronDownIcon
                className={cn("size-3.5 shrink-0 transition-transform duration-150", summaryOpen ? "rotate-0" : "-rotate-90")}
                strokeWidth={1.6}
              />
              <span>{summaryOpen ? "收起折叠摘要" : "查看折叠摘要"}</span>
            </CollapsibleTrigger>
            {/* 收起时直接卸载内容节点，避免折叠动画或样式残留导致半截文字露出 */}
            {summaryOpen && (
              <CollapsibleContent className="overflow-hidden">
                <div className="max-h-48 overflow-y-auto pb-3 text-xs leading-relaxed wrap-anywhere whitespace-pre-wrap text-muted-foreground">
                  {summaryText}
                </div>
              </CollapsibleContent>
            )}
          </Collapsible>
        )}

        <div className="iris-conversation min-h-0 flex-1 overflow-y-auto px-6 py-2">
          {loading ? (
            <p className="py-10 text-center text-xs text-muted-foreground">正在读取原文…</p>
          ) : error ? (
            <p role="alert" className="py-10 text-center text-xs text-destructive">{error}</p>
          ) : messages.length === 0 ? (
            <p className="py-10 text-center text-xs text-muted-foreground">该任务段没有可展示的原文消息</p>
          ) : (
            messages.map((message) => (
              <article
                className="task-block-message border-b border-border/40 py-4 last:border-b-0"
                key={message.id}
              >
                <div className="mb-1.5 text-xs font-medium leading-4 text-muted-foreground">
                  {message.role === "user" ? "用户" : message.role === "assistant" ? "助手" : message.role}
                </div>
                <MessageResponse className="text-reading text-foreground">{message.text}</MessageResponse>
              </article>
            ))
          )}
        </div>
      </DialogContent>
    </Dialog>
  )
}