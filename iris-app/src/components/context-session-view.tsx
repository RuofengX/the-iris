// 统一的底层会话视图：副窗口与主窗口「在此查看子会话」共用同一套渲染与交互。
// 数据完全来自 `/api/contexts/{id}` 快照 + `/events` SSE 流，不维护本地消息账本：
// - 首挂载拉快照，随后订阅事件；
// - 事件按 `seq`/`snapshot` 规则经纯函数 `applyContextStreamEvent` 归约；
// - 底部复用 `Composer`，发消息调 `sendContextChat`、停止调 `cancelContextChat`；
// - 工具卡审批调现有 `postApproval` 并本地更新 part。

import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import { ChatConversation } from "@/components/conversation"
import { Composer } from "@/components/composer"
import { TaskBlockDetailDialog } from "@/components/task-block-detail-dialog"
import { GenerativeUIProvider } from "@/components/generative-ui"
import {
  ArrowRightIcon,
  BlocksIcon,
  ChevronLeftIcon,
} from "@/components/icons"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import {
  cancelContextChat,
  getContextBlock,
  getContextSnapshot,
  openSessionWindow,
  postApproval,
  sendContextChat,
  subscribeContextEvents,
} from "@/lib/api"
import {
  EMPTY_CONTEXT_STREAM,
  applyContextStreamEvent,
  appendLocalUserMessage,
  countPendingApprovals,
  mergedMessages,
  patchApprovalDecision,
  type ContextStreamState,
} from "@/lib/context-stream"
import { setWindowTitle, startWindowDrag } from "@/lib/desktop"
import { detectNewBrowserOpen } from "@/lib/browser-auto"
import {
  resolveDelegateTarget,
  waitForDelegateContext,
} from "@/lib/delegate"
import { describeWindowOpenError, shortContextId } from "@/lib/window-url"
import type {
  CompactBlockInfo,
  Decision,
  ToolPart,
} from "@/lib/types"

export type ContextSessionViewProps = {
  agentRef: string
  contextId: string
  /** window = 独立副窗口；embedded = 主窗口内嵌查看。 */
  mode: "window" | "embedded"
  /** 标题提示（智能体名 / 会话名），用于顶栏与窗口标题。 */
  titleHint?: string
  /** 副窗口：「在主窗口打开」。 */
  onOpenInMainWindow?: () => void
  /** 内嵌模式：「返回主会话」。 */
  onReturnToMain?: () => void
  /** 会话标题变化回调（用于主窗口同步刷新左侧栏历史会话标题）。 */
  onTitleChange?: (title: string) => void
  /** 模型新发起 browser_open 时回调：外层自动展开本窗口浏览器面板并切到该实例。 */
  onBrowserAutoOpen?: (instanceId: string | null) => void
  mainLabel?: string
}

export function ContextSessionView({
  agentRef,
  contextId,
  mode,
  titleHint,
  onOpenInMainWindow,
  onReturnToMain,
  onTitleChange,
  onBrowserAutoOpen,
  mainLabel,
}: ContextSessionViewProps) {
  const [state, setState] = useState<ContextStreamState>(EMPTY_CONTEXT_STREAM)
  const [loaded, setLoaded] = useState(false)
  const [loadError, setLoadError] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
  const [blocksOpen, setBlocksOpen] = useState(false)
  /** 当前在看的折叠块原文（null = 未打开）。 */
  const [blockDetail, setBlockDetail] = useState<{
    block: CompactBlockInfo
    loading: boolean
    error: string | null
    summary?: string
    topic?: string | null
    messages: Array<{
      id: string
      role: string
      parts: Array<{ type: string; text: string }>
    }>
  } | null>(null)

  // 模型调用 browser_open 时自动展开浏览器（仅运行中的新工具卡触发，打开旧历史不弹）。
  const seenBrowserToolsRef = useRef<Set<string> | null>(null)
  useEffect(() => {
    if (seenBrowserToolsRef.current === null) {
      seenBrowserToolsRef.current = new Set()
      detectNewBrowserOpen(seenBrowserToolsRef.current, mergedMessages(state) as never)
      return
    }
    if (!state.running) return
    const found = detectNewBrowserOpen(seenBrowserToolsRef.current, mergedMessages(state) as never)
    if (found !== undefined) onBrowserAutoOpen?.(found)
  }, [state, onBrowserAutoOpen])

  // 切换目标会话时重置本地状态。
  const targetKey = `${agentRef}!${contextId}`
  const lastTargetRef = useRef("")
  if (lastTargetRef.current !== targetKey) {
    lastTargetRef.current = targetKey
    setState(EMPTY_CONTEXT_STREAM)
    setLoaded(false)
    setLoadError(null)
    setNotice(null)
    setBlockDetail(null)
  }

  useEffect(() => {
    if (!notice) return
    const timer = window.setTimeout(() => setNotice(null), 2600)
    return () => window.clearTimeout(timer)
  }, [notice])

  // 首挂载拉快照，随后订阅 SSE；事件全部经纯函数归约。
  // 若 SSE 已经先送来首帧 snapshot（带 seq，更新），HTTP 快照结果直接丢弃，
  // 避免旧快照把 lastSeq 重置并导致后续增量重字。
  const streamStartedRef = useRef(false)
  useEffect(() => {
    let disposed = false
    streamStartedRef.current = false
    setLoaded(false)
    setLoadError(null)
    void getContextSnapshot(agentRef, contextId)
      .then((snapshot) => {
        if (disposed) return
        if (!streamStartedRef.current) {
          setState((prev) =>
            applyContextStreamEvent(prev, "snapshot", {
              ...snapshot,
              agent_ref: snapshot.agent_ref || agentRef,
              context_id: snapshot.context_id || contextId,
            })
          )
        }
        setLoaded(true)
      })
      .catch((err) => {
        if (disposed) return
        setLoadError(err instanceof Error ? err.message : "无法读取会话快照")
        setLoaded(true)
      })

    const unsubscribe = subscribeContextEvents(agentRef, contextId, {
      onEvent: (event, payload) => {
        if (disposed) return
        streamStartedRef.current = true
        setLoaded(true)
        setState((prev) => applyContextStreamEvent(prev, event, payload))
      },
    })
    return () => {
      disposed = true
      unsubscribe()
    }
  }, [agentRef, contextId])

  // 副窗口：把当前会话名/上下文短码设为窗口标题（Tauri 环境静默降级）。
  const displayTitle =
    state.title || titleHint || `子会话 ${shortContextId(contextId)}`
  useEffect(() => {
    if (mode !== "window") return
    setWindowTitle(displayTitle)
  }, [mode, displayTitle])
  // 标题（含后端自动生成的即时/模型精炼标题）变化时通知外层刷新侧栏列表。
  const lastNotifiedTitleRef = useRef<string | null>(null)
  useEffect(() => {
    if (!state.title) return
    if (lastNotifiedTitleRef.current === state.title) return
    lastNotifiedTitleRef.current = state.title
    onTitleChange?.(state.title)
  }, [state.title, onTitleChange])

  const messages = useMemo(() => mergedMessages(state), [state])
  const streaming = state.running
  const pendingApprovals = useMemo(() => countPendingApprovals(state), [state])
  const compact = state.compact
  const blocks = compact?.blocks ?? []
  const usagePercent = compact && compact.model_context_limit > 0
    ? Math.min(999, Math.round((compact.view_tokens_estimate / compact.model_context_limit) * 100))
    : null

  const handleApproval = useCallback(
    async (tool: ToolPart, decision: Decision) => {
      const approvalId = tool.approval?.id
      if (!approvalId) return
      try {
        // 先确认后端接受审批，再更新本地视图；失败不写乐观结论，审批闸口可重试。
        await postApproval(approvalId, decision)
        setState((prev) => patchApprovalDecision(prev, approvalId, decision))
      } catch (err) {
        setNotice(err instanceof Error ? err.message : "审批提交失败")
        throw err
      }
    },
    []
  )

  const handleSubmit = useCallback(
    async (text: string) => {
      const trimmed = text.trim()
      if (!trimmed) return
      // 本地乐观上屏（下一次 snapshot 会全量对齐）。
      setState((prev) => appendLocalUserMessage(prev, trimmed, `local-${crypto.randomUUID()}`))
      try {
        await sendContextChat(agentRef, contextId, trimmed)
      } catch (err) {
        setNotice(err instanceof Error ? err.message : "发送失败")
      }
    },
    [agentRef, contextId]
  )

  const handleStop = useCallback(async () => {
    try {
      await cancelContextChat(agentRef, contextId)
    } catch {
      // 取消失败时也提示，但不阻断继续输入。
      setNotice("停止请求未送达")
    }
  }, [agentRef, contextId])

  // 委派卡「新窗口打开」：有 context_id 直接开窗口（幂等聚焦）；
  // 没有时轮询当前会话快照等子会话建立，15 秒超时或立即失败则抛出友好错误。
  const delegateActions = useMemo(
    () => ({
      onOpenWindow: async (tool: ToolPart) => {
        const initial = resolveDelegateTarget(tool)
        if (initial.contextId) {
          await openDelegateWindow(initial.agentRef, initial.contextId)
          return
        }
        const result = await waitForDelegateContext({
          toolCallId: tool.id,
          poll: async () => {
            const snapshot = await getContextSnapshot(agentRef, contextId)
            return (snapshot.messages ?? []).flatMap((message) => message.parts)
          },
        })
        if (!result.ok) {
          throw new Error(
            result.reason === "timeout"
              ? "等待子会话超时，请稍后重试"
              : "本次委派已失败或取消"
          )
        }
        await openDelegateWindow(result.agentRef, result.contextId)
      },
    }),
    [agentRef, contextId]
  )

  const openBlock = useCallback(
    async (block: CompactBlockInfo) => {
      setBlockDetail({ block, loading: true, error: null, messages: [] })
      try {
        const detail = await getContextBlock(agentRef, contextId, block.block_id)
        setBlockDetail((prev) =>
          prev && prev.block.block_id === block.block_id
            ? {
                block,
                loading: false,
                error: null,
                summary: detail.summary ?? block.summary,
                topic: detail.topic ?? block.topic,
                messages: toReadonlyMessages(detail.messages),
              }
            : prev
        )
      } catch (err) {
        setBlockDetail((prev) =>
          prev && prev.block.block_id === block.block_id
            ? {
                block,
                loading: false,
                error: err instanceof Error ? err.message : "无法读取折叠块原文",
                messages: [],
              }
            : prev
        )
      }
    },
    [agentRef, contextId]
  )

  const bar = (
    <div
      className="context-session-bar flex h-7 shrink-0 select-none items-center gap-2 border-b border-border/60 bg-sidebar/60 px-3 text-caption text-muted-foreground"
      onMouseDown={(event) => {
        // 副窗口自绘顶栏：在非交互区按下即拖动。
        if (mode !== "window" || event.button !== 0 || event.detail > 1) return
        const el = event.target as HTMLElement | null
        if (el?.closest("button, input, textarea, a, [role='button']")) return
        startWindowDrag()
      }}
    >
      {mode === "embedded" && (
        <Button
          className="h-6 shrink-0 gap-1 rounded-[4px] px-1.5 text-caption font-normal"
          onClick={onReturnToMain}
          size="xs"
          title={mainLabel ? `返回${mainLabel}` : "返回主会话"}
          type="button"
          variant="ghost"
        >
          <ChevronLeftIcon className="size-3.5" strokeWidth={1.6} />
          {mainLabel ? `返回${mainLabel}` : "返回"}
        </Button>
      )}
      <span className="min-w-0 flex-1 truncate text-xs font-medium leading-4 text-foreground" title={displayTitle}>
        {displayTitle}
      </span>
      {/* 右侧元信息徽标与操作按钮收进固定右组：间距统一 6px，互不挤压标题 */}
      <div className="flex shrink-0 items-center gap-1.5">
        {mode === "embedded" && (
          <span
            className="hidden shrink-0 font-mono text-caption leading-4 text-muted-foreground sm:inline"
            title={`上下文 ${contextId}`}
          >
            {shortContextId(contextId)}
          </span>
        )}
        {usagePercent !== null && (
          <span
            className="inline-flex h-5 shrink-0 items-center rounded-[4px] border border-border/60 bg-muted/60 px-1.5 font-mono text-caption leading-4 tabular-nums"
            title={`上下文估算 ${compact?.view_tokens_estimate ?? 0} / ${compact?.model_context_limit ?? 0} tokens`}
          >
            {usagePercent}%
          </span>
        )}
        {pendingApprovals > 0 && (
          <span className="inline-flex h-5 shrink-0 items-center rounded-[4px] bg-amber-500/15 px-1.5 text-caption leading-4 text-amber-700 dark:text-amber-300">
            待审批 {pendingApprovals}
          </span>
        )}
        <Button
          className="h-6 shrink-0 gap-1 rounded-[4px] px-1.5 text-caption font-normal leading-4"
          disabled={blocks.length === 0}
          onClick={() => setBlocksOpen(true)}
          size="xs"
          title={blocks.length ? "查看任务段" : "本会话还没有任务段"}
          type="button"
          variant="ghost"
        >
          <BlocksIcon className="size-3.5" strokeWidth={1.5} />
          任务段{blocks.length > 0 ? ` ${blocks.length}` : ""}
        </Button>
        {mode === "window" && onOpenInMainWindow && (
          <Button
            className="h-6 shrink-0 gap-1 rounded-[4px] px-1.5 text-caption font-normal leading-4"
            onClick={onOpenInMainWindow}
            size="xs"
            title="在主窗口打开"
            type="button"
            variant="outline"
          >
            <ArrowRightIcon className="size-3.5" strokeWidth={1.6} />
            在主窗口打开
          </Button>
        )}
      </div>
    </div>
  )

  return (
    <div className="context-session-view flex h-full min-h-0 min-w-0 flex-1 flex-col">
      {bar}
      {!loaded ? (
        <div role="status" className="flex flex-1 items-center justify-center text-muted-foreground">
          正在读取会话…
        </div>
      ) : loadError && messages.length === 0 ? (
        <div role="alert" className="flex flex-1 flex-col items-center justify-center gap-2 text-muted-foreground">
          <span>{loadError}</span>
          <Button
            onClick={() => {
              setLoaded(false)
              setLoadError(null)
              setState(EMPTY_CONTEXT_STREAM)
              void getContextSnapshot(agentRef, contextId)
                .then((snapshot) => {
                  setState((prev) => applyContextStreamEvent(prev, "snapshot", snapshot))
                  setLoaded(true)
                })
                .catch((err) => {
                  setLoadError(err instanceof Error ? err.message : "无法读取会话快照")
                  setLoaded(true)
                })
            }}
            size="sm"
            type="button"
            variant="outline"
          >
            重试
          </Button>
        </div>
      ) : (
        <>
          <GenerativeUIProvider>
            <ChatConversation
              messages={messages}
              onApproval={handleApproval}
              delegateActions={delegateActions}
            />
          </GenerativeUIProvider>
          <Composer
            empty={messages.length === 0}
            model={null}
            onConfigure={() => {}}
            onStop={() => void handleStop()}
            onSubmit={(text) => void handleSubmit(text)}
            onSuggestion={(text) => void handleSubmit(text)}
            placeholder="继续对话，与主会话一样直接输入…"
            showModelButton={false}
            streaming={streaming}
          />
        </>
      )}

      {notice && (
        <div
          role="status"
          className="pointer-events-none fixed bottom-20 left-1/2 z-[60] -translate-x-1/2 rounded-lg border bg-popover px-3.5 py-2 text-xs text-foreground shadow-lg"
        >
          {notice}
        </div>
      )}

      {/* 任务段列表弹窗：只读查看折叠块摘要，点开看原文 */}
      <Dialog onOpenChange={setBlocksOpen} open={blocksOpen}>
        <DialogContent className="flex max-h-[80dvh] flex-col gap-3 sm:max-w-[560px]">
          <DialogHeader>
            <DialogTitle>任务段</DialogTitle>
            <DialogDescription>
              本会话已折叠的上下文摘要。查看原文不会改变当前折叠状态。
            </DialogDescription>
          </DialogHeader>
          <div className="min-h-0 flex-1 overflow-y-auto pr-1">
            <div className="flex flex-col gap-1">
              {blocks.map((block) => (
                <button
                  className="flex w-full min-w-0 flex-col gap-1 rounded-[var(--radius)] border border-border/60 bg-card/70 px-2.5 py-2 text-left transition-colors hover:border-primary/40 hover:bg-muted/50"
                  key={block.block_id}
                  onClick={() => void openBlock(block)}
                  title={`${block.topic || block.block_id}\n${block.summary || block.summary_preview}`}
                  type="button"
                >
                  <span className="flex min-w-0 items-center gap-1.5 text-xs font-medium leading-4 text-foreground">
                    <span className="shrink-0 rounded-[3px] bg-muted px-1 font-mono text-caption font-normal leading-4 text-muted-foreground">
                      {block.tier}
                    </span>
                    <span className="min-w-0 flex-1 truncate">{block.topic || block.summary_preview || block.block_id}</span>
                  </span>
                  <span className="truncate text-caption leading-4 text-muted-foreground">
                    {block.summary_preview || block.summary}
                  </span>
                  <span className="font-mono text-caption leading-4 text-muted-foreground/80">
                    {block.start_ref}–{block.end_ref} · 约 {block.folded_chars} 字符
                  </span>
                </button>
              ))}
            </div>
          </div>
        </DialogContent>
      </Dialog>

      {/* 折叠块原文弹窗（与侧栏共用同一详情组件） */}
      <TaskBlockDetailDialog
        block={
          blockDetail
            ? {
                ...blockDetail.block,
                summary: blockDetail.summary ?? blockDetail.block.summary,
                topic: blockDetail.topic ?? blockDetail.block.topic,
              }
            : null
        }
        error={blockDetail?.error ?? null}
        loading={blockDetail?.loading ?? false}
        messages={(blockDetail?.messages ?? []).map((message) => ({
          id: message.id,
          role: message.role,
          text: message.parts.map((part) => part.text).filter(Boolean).join("\n"),
        }))}
        onOpenChange={(next) => {
          if (!next) setBlockDetail(null)
        }}
      />
    </div>
  )
}

/** 调用后端为子会话开窗，并把失败（501 无头模式等）翻成友好中文错误。 */
async function openDelegateWindow(agentRef: string, contextId: string): Promise<void> {
  try {
    await openSessionWindow({ agent_ref: agentRef, context_id: contextId })
  } catch (err) {
    throw new Error(describeWindowOpenError(err))
  }
}

/** 把折叠块原文消息拍平成只读文本。 */
function toReadonlyMessages(
  messages?: Array<{ id: string; role: string; parts: Array<{ type: string; text?: string }> }>
): Array<{ id: string; role: string; parts: Array<{ type: string; text: string }> }> {
  if (!Array.isArray(messages)) return []
  return messages.map((message) => ({
    id: message.id,
    role: message.role,
    parts: (message.parts ?? [])
      .filter((part) => part.type === "text" && typeof part.text === "string")
      .map((part) => ({ type: part.type, text: part.text as string })),
  }))
}
