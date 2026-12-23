// Iris 单会话界面：顶栏 → 会话流 → 输入框。

import { useCallback, useEffect, useRef, useState } from "react"
import { AmbientDotField } from "@/components/focus-atmosphere"
import { ChatConversation } from "@/components/conversation"
import { Composer } from "@/components/composer"
import { ModelDialog } from "@/components/model-dialog"
import { ToolDialog } from "@/components/tool-dialog"
import { TopBar } from "@/components/top-bar"
import {
  archiveTopic,
  cancelChat,
  getState,
  postApproval,
  putPolicyActive,
  putPolicySet,
  resetSession,
  streamChat,
} from "@/lib/api"
import {
  applyChatEvent,
  normalizeRestoredMessages,
  setApprovalDecision,
  settleStreamingParts,
} from "@/lib/stream"
import { TooltipProvider } from "@/components/ui/tooltip"
import type {
  AppState,
  Decision,
  PolicyValue,
  ToolPart,
  UiMessage,
} from "@/lib/types"

export default function App() {
  const [state, setState] = useState<AppState | null>(null)
  const [messages, setMessages] = useState<UiMessage[]>([])
  const [streaming, setStreaming] = useState(false)
  const [dialogOpen, setDialogOpen] = useState(false)
  const [toolsOpen, setToolsOpen] = useState(false)
  const [notice, setNotice] = useState<string | null>(null)
  const abortRef = useRef<AbortController | null>(null)
  const atmosphereRef = useRef<HTMLDivElement>(null)
  const initialised = useRef(false)

  const reload = useCallback(async () => {
    try {
      const next = await getState()
      setState(next)
      if (!initialised.current) {
        initialised.current = true
        setMessages(normalizeRestoredMessages(next.session.messages))
        if (!next.configured) {
          setDialogOpen(true)
        }
      }
    } catch {
      // 后端未启动时保持界面可用，状态点会显示未连接。
    }
  }, [])

  useEffect(() => {
    void reload()
  }, [reload])

  useEffect(() => {
    return () => {
      abortRef.current?.abort()
    }
  }, [])

  const flash = useCallback((text: string) => {
    setNotice(text)
    window.setTimeout(() => setNotice(null), 2400)
  }, [])

  const sendMessage = useCallback(
    async (raw: string) => {
      const text = raw.trim()
      if (!text || streaming) {
        return
      }

      const userMessage: UiMessage = {
        id: crypto.randomUUID(),
        role: "user",
        parts: [{ type: "text", text }],
      }
      const assistantId = crypto.randomUUID()
      const assistantMessage: UiMessage = {
        id: assistantId,
        role: "assistant",
        parts: [],
        streaming: true,
      }

      setMessages((prev) => [...prev, userMessage, assistantMessage])
      setStreaming(true)

      const controller = new AbortController()
      abortRef.current = controller

      const patch = (fn: (message: UiMessage) => UiMessage) => {
        setMessages((prev) =>
          prev.map((message) =>
            message.id === assistantId ? fn(message) : message
          )
        )
      }

      try {
        for await (const event of streamChat(text, controller.signal)) {
          if (event.event === "done") {
            continue
          }
          let payload: unknown = null
          try {
            payload = JSON.parse(event.data)
          } catch {
            continue
          }
          patch((message) => applyChatEvent(message, event.event, payload))
        }
      } catch (err) {
        if (!controller.signal.aborted) {
          const message =
            err instanceof Error ? err.message : "网络错误，请检查后端是否运行。"
          patch((current) => ({ ...current, error: message }))
        }
      } finally {
        const aborted = controller.signal.aborted
        setMessages((prev) =>
          prev.flatMap((message) => {
            if (message.id !== assistantId) {
              return [message]
            }
            // 被中止且一个字都没收到：不留空助手气泡。
            if (aborted && message.parts.length === 0) {
              return []
            }
            // 流结束或被中止时，尚未返回结果的工具一律收尾为非运行态（不伪造成功输出）。
            const settledParts = settleStreamingParts(message.parts, aborted)
            return [{ ...message, parts: settledParts, streaming: false }]
          })
        )
        setStreaming(false)
        abortRef.current = null
        // 拿到 done 事件后刷新状态（contextId 可能变化）。
        void reload()
      }
    },
    [reload, streaming]
  )

  const stopStreaming = useCallback(async () => {
    try {
      await cancelChat()
    } catch {
      // 取消失败时也停止本地读取。
    }
    abortRef.current?.abort()
  }, [])

  const handleApproval = useCallback(
    async (tool: ToolPart, decision: Decision) => {
      const approvalId = tool.approval?.id
      if (!approvalId) {
        return
      }
      try {
        // 先确认后端接受了审批，再改本地状态；失败时不写乐观结论，审批闸口保持可重试。
        await postApproval(approvalId, decision)
        setMessages((prev) =>
          prev.map((message) => ({
            ...message,
            parts: setApprovalDecision(message.parts, approvalId, decision),
          }))
        )
      } catch (err) {
        flash(err instanceof Error ? err.message : "审批提交失败。")
        throw err
      }
    },
    [flash]
  )

  const handleReset = useCallback(async () => {
    if (!window.confirm("清空当前会话？归档的 memory 目录不会受影响。")) {
      return
    }
    abortRef.current?.abort()
    setStreaming(false)
    try {
      await resetSession()
      setMessages([])
      await reload()
    } catch (err) {
      flash(err instanceof Error ? err.message : "清空失败。")
    }
  }, [flash, reload])

  const handleArchive = useCallback(async () => {
    try {
      await archiveTopic()
      // 归档后会话清空：后端重置了会话，这里也清掉屏上的消息。
      setMessages([])
      flash("当前话题已归档，会话已清空。")
      await reload()
    } catch (err) {
      flash(err instanceof Error ? err.message : "归档失败。")
    }
  }, [flash, reload])

  const handlePolicyChange = useCallback(
    async (name: string) => {
      try {
        await putPolicyActive(name)
        await reload()
      } catch (err) {
        flash(err instanceof Error ? err.message : "策略切换失败。")
      }
    },
    [flash, reload]
  )

  // 改当前策略集里工具的三元状态（开 / 审查 / 关）：改完立刻写回策略集。
  const handleSetToolsPolicy = useCallback(
    async (entries: Record<string, PolicyValue>) => {
      if (!state) {
        return
      }
      const active = state.policy.active
      const nextSet = { ...(state.policy.sets[active] ?? {}), ...entries }
      setState((prev) =>
        prev
          ? {
              ...prev,
              policy: {
                ...prev.policy,
                sets: { ...prev.policy.sets, [active]: nextSet },
              },
            }
          : prev
      )
      try {
        await putPolicySet(active, nextSet)
      } catch (err) {
        flash(err instanceof Error ? err.message : "工具状态保存失败。")
        void reload()
      }
    },
    [flash, reload, state]
  )

  const handleSavePolicy = useCallback(
    async (name: string, tools: Record<string, PolicyValue>) => {
      try {
        await putPolicySet(name.trim(), tools)
        flash(`已保存策略集：${name.trim()}`)
        await reload()
      } catch (err) {
        flash(err instanceof Error ? err.message : "策略集保存失败。")
      }
    },
    [flash, reload]
  )

  return (
    <TooltipProvider>
      <div className="flex h-dvh w-full flex-col bg-background text-foreground">
        <TopBar
          hasMessages={messages.length > 0}
          onArchive={handleArchive}
          onOpenSettings={() => setDialogOpen(true)}
          onOpenTools={() => setToolsOpen(true)}
          onResetSession={handleReset}
          state={state}
          streaming={streaming}
        />

        {/* 背景波点铺满顶栏以下整个窗口；光与高亮只出现在 running 工具卡上。 */}
        <div
          ref={atmosphereRef}
          className="relative flex min-h-0 flex-1 flex-col overflow-hidden"
        >
          <AmbientDotField containerRef={atmosphereRef} />
          <div className="relative z-10 flex min-h-0 flex-1 flex-col">
            <ChatConversation
              messages={messages}
              onApproval={handleApproval}
              onSuggestion={(text) => void sendMessage(text)}
            />

            <Composer
              model={state?.model}
              onStop={() => void stopStreaming()}
              onSubmit={(text) => void sendMessage(text)}
              streaming={streaming}
            />
          </div>
        </div>

        <ModelDialog
          configured={Boolean(state?.configured)}
          onOpenChange={setDialogOpen}
          onSaved={reload}
          open={dialogOpen}
          state={state}
        />

        <ToolDialog
          onOpenChange={setToolsOpen}
          onSavePolicy={(name, tools) => void handleSavePolicy(name, tools)}
          onSelectPolicy={handlePolicyChange}
          onSetGroup={(tools, value) =>
            void handleSetToolsPolicy(
              Object.fromEntries(tools.map((tool) => [tool, value]))
            )
          }
          onSetTool={(tool, value) =>
            void handleSetToolsPolicy({ [tool]: value })
          }
          open={toolsOpen}
          state={state}
        />

        {notice && (
          <div className="pointer-events-none fixed bottom-24 left-1/2 z-50 -translate-x-1/2 border bg-background/95 px-3 py-1.5 text-foreground text-xs">
            {notice}
          </div>
        )}
      </div>
    </TooltipProvider>
  )
}
