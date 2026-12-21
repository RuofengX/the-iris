// Iris 单会话界面：顶栏 → 会话流 → 输入框。

import { useCallback, useEffect, useRef, useState } from "react"
import { ChatConversation } from "@/components/conversation"
import { Composer } from "@/components/composer"
import { ModelDialog } from "@/components/model-dialog"
import { TopBar } from "@/components/top-bar"
import {
  archiveTopic,
  cancelChat,
  getState,
  postApproval,
  putPolicyActive,
  putPolicySet,
  putTools,
  resetSession,
  streamChat,
} from "@/lib/api"
import {
  applyChatEvent,
  setApprovalDecision,
} from "@/lib/stream"
import { TooltipProvider } from "@/components/ui/tooltip"
import type { AppState, Decision, ToolPart, UiMessage } from "@/lib/types"

export default function App() {
  const [state, setState] = useState<AppState | null>(null)
  const [messages, setMessages] = useState<UiMessage[]>([])
  const [streaming, setStreaming] = useState(false)
  const [dialogOpen, setDialogOpen] = useState(false)
  const [notice, setNotice] = useState<string | null>(null)
  const abortRef = useRef<AbortController | null>(null)
  const initialised = useRef(false)

  const reload = useCallback(async () => {
    try {
      const next = await getState()
      setState(next)
      if (!initialised.current) {
        initialised.current = true
        setMessages(next.session.messages)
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
            return [{ ...message, streaming: false }]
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
      setMessages((prev) =>
        prev.map((message) => ({
          ...message,
          parts: setApprovalDecision(message.parts, approvalId, decision),
        }))
      )
      try {
        await postApproval(approvalId, decision)
      } catch (err) {
        flash(err instanceof Error ? err.message : "审批提交失败。")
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
      flash("当前话题已归档。")
      await reload()
    } catch (err) {
      flash(err instanceof Error ? err.message : "归档失败。")
    }
  }, [flash, reload])

  const handleToolsChange = useCallback(
    async (tools: Record<string, boolean>) => {
      setState((prev) => (prev ? { ...prev, tools } : prev))
      try {
        await putTools(tools)
      } catch (err) {
        flash(err instanceof Error ? err.message : "工具开关保存失败。")
        void reload()
      }
    },
    [flash, reload]
  )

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

  const handleSavePolicy = useCallback(async () => {
    if (!state) {
      return
    }
    const name = window.prompt("新策略集名称", `${state.policy.active}-custom`)
    if (!name || !name.trim()) {
      return
    }
    const current = state.policy.sets[state.policy.active] ?? {}
    try {
      await putPolicySet(name.trim(), current)
      flash(`已保存策略集：${name.trim()}`)
      await reload()
    } catch (err) {
      flash(err instanceof Error ? err.message : "策略集保存失败。")
    }
  }, [flash, reload, state])

  return (
    <TooltipProvider>
      <div className="flex h-dvh w-full flex-col bg-background text-foreground">
        <TopBar
          onArchive={handleArchive}
          onOpenSettings={() => setDialogOpen(true)}
          onPolicyChange={handlePolicyChange}
          onResetSession={handleReset}
          onSavePolicy={handleSavePolicy}
          state={state}
        />

        <ChatConversation
          messages={messages}
          onApproval={handleApproval}
          onSuggestion={(text) => void sendMessage(text)}
        />

        <Composer
          onStop={() => void stopStreaming()}
          onSubmit={(text) => void sendMessage(text)}
          onToolsChange={handleToolsChange}
          state={state}
          streaming={streaming}
        />

        <ModelDialog
          configured={Boolean(state?.configured)}
          onOpenChange={setDialogOpen}
          onSaved={reload}
          open={dialogOpen}
          state={state}
        />

        {notice && (
          <div className="pointer-events-none fixed bottom-24 left-1/2 z-50 -translate-x-1/2 rounded-md border bg-popover px-3 py-1.5 text-popover-foreground text-sm shadow-lg">
            {notice}
          </div>
        )}
      </div>
    </TooltipProvider>
  )
}
