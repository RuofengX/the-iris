// Iris 主界面：顶栏 → 当前会话流（可右侧分栏内嵌浏览器）→ 输入框。
// 多会话状态按 conversation_id 分开存：切换只换正在看的会话，不中断其他会话的后台流。

import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import { AgentSidebar, describeAgent } from "@/components/sidebar"
import { AgentAvatar } from "@/components/agent-avatar"
import { PanelLeft } from "@/components/icons"
import { BrowserPanel } from "@/components/browser-panel"
import { ChatConversation } from "@/components/conversation"
import { GenerativeUIProvider, type GenerativeAction } from "@/components/generative-ui"
import { Composer } from "@/components/composer"
import { ModelDialog } from "@/components/model-dialog"
import { PairPinDialog } from "@/components/pair-pin-dialog"
import { PeerDialog } from "@/components/peer-dialog"
import { ToolDialog } from "@/components/tool-dialog"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { TopBar } from "@/components/top-bar"
import { SkinPreviewDock } from "@/components/skin-preview-dock"
import {
  archiveTopic,
  cancelChat,
  createConversation,
  getAgents,
  getConversation,
  getPairingSessions,
  getState,
  listConversations,
  patchConversation,
  postApproval,
  putPolicyActive,
  putPolicySet,
  resetConversation,
  resetSession,
  streamChat,
} from "@/lib/api"
import {
  applyChatEvent,
  normalizeRestoredMessages,
  provisionalTitle,
  setApprovalDecision,
  settleStreamingParts,
} from "@/lib/stream"
import { nextUnarchivedConversationId } from "@/lib/conversation-archive"
import { TooltipProvider } from "@/components/ui/tooltip"
import { Button } from "@/components/ui/button"
import { Badge } from "@/components/ui/badge"
import type {
  AgentInfo,
  AppState,
  ConversationRuntime,
  ConversationSummary,
  Decision,
  PairingSession,
  PolicyValue,
  ToolPart,
  UiMessage,
} from "@/lib/types"

const LEGACY_CONVERSATION_ID = "local"
const LOCAL_IRIS_REF = "local:iris"

function emptyRuntime(id: string, agentRef: string, title: string): ConversationRuntime {
  return {
    id,
    agent_ref: agentRef,
    title,
    context_id: null,
    task_id: null,
    messages: [],
    streaming: false,
  }
}

export default function App() {
  const [state, setState] = useState<AppState | null>(null)
  const [agents, setAgents] = useState<AgentInfo[]>([])
  const [conversations, setConversations] = useState<ConversationSummary[]>([])
  /** 所有会话的界面运行态，按 conversation_id 存。 */
  const [runtimes, setRuntimes] = useState<Record<string, ConversationRuntime>>({})
  const [currentId, setCurrentId] = useState<string>(LEGACY_CONVERSATION_ID)
  const [legacyMode, setLegacyMode] = useState(true)

  const [dialogOpen, setDialogOpen] = useState(false)
  const [toolsOpen, setToolsOpen] = useState(false)
  const [peersOpen, setPeersOpen] = useState(false)
  const [browserOpen, setBrowserOpen] = useState(false)
  const [sidebarOpen, setSidebarOpen] = useState<boolean>(() => {
    try {
      return window.localStorage.getItem("iris.sidebar.open") !== "0"
    } catch {
      return true
    }
  })
  const [openPairing, setOpenPairing] = useState(false)
  const [pairingSessions, setPairingSessions] = useState<PairingSession[]>([])
  const [loadFailed, setLoadFailed] = useState(false)
  const [notice, setNotice] = useState<string | null>(null)

  /** 每个会话一个 AbortController：只取消该会话自己的流。 */
  const abortRef = useRef<Record<string, AbortController>>({})
  const initialised = useRef(false)
  const currentIdRef = useRef(currentId)
  currentIdRef.current = currentId

  const flash = useCallback((text: string) => setNotice(text), [])
  useEffect(() => {
    if (!notice) return
    const timer = window.setTimeout(() => setNotice(null), 2400)
    return () => window.clearTimeout(timer)
  }, [notice])

  const refreshConversationList = useCallback(async () => {
    const list = await listConversations()
    if (list) {
      setConversations(list)
      setRuntimes((prev) => {
        const nextMap = { ...prev }
        for (const summary of list) {
          const existing = nextMap[summary.id]
          if (existing) {
            nextMap[summary.id] = {
              ...existing,
              agent_ref: summary.agent_ref || existing.agent_ref,
              title: summary.title || existing.title,
              context_id: summary.context_id ?? existing.context_id,
            }
          }
        }
        return nextMap
      })
    }
  }, [])

  // ---- 初始加载：优先多会话接口，失败降级到旧单会话 ------------------------
  const loadDirectory = useCallback(async () => {
    const [agentList, convList] = await Promise.all([
      getAgents(),
      listConversations(),
    ])
    if (agentList) setAgents(agentList)
    if (convList) {
      setConversations(convList)
      setLegacyMode(false)
      return convList
    }
    return null
  }, [])

  const refreshAgents = useCallback(async () => {
    const agentList = await getAgents()
    if (agentList) setAgents(agentList)
  }, [])

  const reload = useCallback(async () => {
    try {
      setLoadFailed(false)
      const next = await getState()
      setState(next)
      if (typeof next.peer_open_pairing === "boolean") {
        setOpenPairing(next.peer_open_pairing)
      }
      const convList = await loadDirectory()
      if (!initialised.current) {
        initialised.current = true
        if (convList && convList.length > 0) {
          // 默认落在「我的会话」里未归档的最近会话，避免一进来跳到已归档或别人发起的会话。
          const first =
            convList.find((c) => !c.archived && c.origin !== "peer") ??
            convList.find((c) => !c.archived) ??
            convList[0]
          let firstMessages = normalizeRestoredMessages(next.session.messages ?? [])
          try {
            const snapshot = await getConversation(first.id)
            if (snapshot.messages) {
              firstMessages = normalizeRestoredMessages(snapshot.messages)
            }
          } catch {
            // 快照暂不可用时回退到 /api/state 的 session.messages。
          }
          setRuntimes({
            [first.id]: {
              ...emptyRuntime(first.id, first.agent_ref, first.title),
              context_id: first.context_id ?? null,
              task_id: first.task_id ?? null,
              messages: firstMessages,
            },
          })
          setCurrentId(first.id)
        } else if (convList) {
          // 新后端但还没有任何会话：建一条默认 `local:iris` 会话。
          try {
            const created = await createConversation({ agent_ref: LOCAL_IRIS_REF })
            setRuntimes({
              [created.id]: {
                ...emptyRuntime(created.id, created.agent_ref ?? LOCAL_IRIS_REF, created.title),
                context_id: created.context_id ?? null,
                task_id: created.task_id ?? null,
                messages: normalizeRestoredMessages(next.session.messages ?? []),
              },
            })
            setCurrentId(created.id)
            void refreshConversationList()
          } catch {
            // 建会话失败时退回旧的单会话形态，界面仍可用。
            setLegacyMode(true)
            setRuntimes({
              [LEGACY_CONVERSATION_ID]: {
                ...emptyRuntime(LEGACY_CONVERSATION_ID, LOCAL_IRIS_REF, "当前会话"),
                context_id: next.session.contextId,
                messages: normalizeRestoredMessages(next.session.messages),
              },
            })
            setCurrentId(LEGACY_CONVERSATION_ID)
          }
        } else {
          // 旧后端（无 /api/conversations）：沿用旧单会话形态。
          setRuntimes({
            [LEGACY_CONVERSATION_ID]: {
              ...emptyRuntime(LEGACY_CONVERSATION_ID, LOCAL_IRIS_REF, "当前会话"),
              context_id: next.session.contextId,
              messages: normalizeRestoredMessages(next.session.messages),
            },
          })
          setCurrentId(LEGACY_CONVERSATION_ID)
        }
        if (!next.configured) {
          setDialogOpen(true)
        }
      } else if (convList) {
        // 已有会话的元数据（标题/更新时间）跟随服务端刷新。
        setRuntimes((prev) => {
          const nextMap = { ...prev }
          for (const summary of convList) {
            const existing = nextMap[summary.id]
            if (existing) {
              nextMap[summary.id] = {
                ...existing,
                agent_ref: summary.agent_ref || existing.agent_ref,
                title: summary.title || existing.title,
                context_id: summary.context_id ?? existing.context_id,
              }
            }
          }
          return nextMap
        })
      }
    } catch {
      setLoadFailed(true)
    }
  }, [loadDirectory, refreshConversationList])

  useEffect(() => {
    void reload()
  }, [reload])

  useEffect(() => {
    return () => {
      for (const controller of Object.values(abortRef.current)) {
        controller.abort()
      }
    }
  }, [])

  // ---- 统一会话列表与对端会话快照轮询 ---------------------------------------
  const conversationsRef = useRef(conversations)
  conversationsRef.current = conversations

  useEffect(() => {
    if (legacyMode) return
    let cancelled = false
    const tick = async () => {
      const list = await listConversations()
      if (cancelled) return
      if (list) setConversations(list)
      const activeId = currentIdRef.current
      const activeSummary = (list ?? conversationsRef.current).find(
        (c) => c.id === activeId
      )
      // 当前正在看对端会话且本机没有在前台跑 SSE 流时，定时同步服务端消息快照。
      if (activeSummary?.origin === "peer" && !abortRef.current[activeId]) {
        try {
          const snapshot = await getConversation(activeId)
          if (cancelled) return
          setRuntimes((prev) => {
            const rt = prev[activeId]
            if (!rt) return prev
            return {
              ...prev,
              [activeId]: {
                ...rt,
                title: snapshot.title || rt.title,
                context_id: snapshot.context_id ?? rt.context_id,
                task_id: snapshot.task_id ?? rt.task_id,
                messages: normalizeRestoredMessages(snapshot.messages ?? [], { live: true }),
              },
            }
          })
        } catch {
          // 快照拉取失败留到下一轮重试。
        }
      }
    }
    const timer = window.setInterval(() => void tick(), 1800)
    void tick()
    return () => {
      cancelled = true
      window.clearInterval(timer)
    }
  }, [legacyMode])

  // ---- 设备弹窗 / PIN 弹窗打开期间每秒轮询配对会话 ---------------------------
  const refreshPairingSessions = useCallback(async () => {
    const sessions = await getPairingSessions()
    setPairingSessions(sessions)
  }, [])

  // 常驻轻量轮询配对会话：无论本机是否打开设备弹窗，局域网对端发起 PIN 配对时都能立即弹出 B 侧 PIN。
  useEffect(() => {
    void refreshPairingSessions()
    const timer = window.setInterval(() => void refreshPairingSessions(), 1200)
    return () => window.clearInterval(timer)
  }, [refreshPairingSessions])

  const current = runtimes[currentId] ?? null
  const streaming = Boolean(current?.streaming)
  const streamingIds = useMemo(
    () =>
      new Set(
        Object.values(runtimes)
          .filter((rt) => rt.streaming)
          .map((rt) => rt.id)
      ),
    [runtimes]
  )

  const patchRuntime = useCallback(
    (id: string, fn: (rt: ConversationRuntime) => ConversationRuntime) => {
      setRuntimes((prev) => {
        const rt = prev[id]
        if (!rt) return prev
        return { ...prev, [id]: fn(rt) }
      })
    },
    []
  )

  const patchMessage = useCallback(
    (conversationId: string, messageId: string, fn: (message: UiMessage) => UiMessage) => {
      patchRuntime(conversationId, (rt) => ({
        ...rt,
        messages: rt.messages.map((message) =>
          message.id === messageId ? fn(message) : message
        ),
      }))
    },
    [patchRuntime]
  )

  // ---- 发送消息：每个会话自己的流 + 只更新对应 conversation_id 的缓存 ----------
  const sendMessage = useCallback(
    async (raw: string) => {
      const text = raw.trim()
      const conversationId = currentIdRef.current
      if (!text) return
      const runtime = runtimes[conversationId]
      if (!runtime) return
      if (runtime.streaming) {
        return
      }

      // 第一条消息点发送：侧栏先立刻把「新对话」换成临时短标题，后台 SSE `title` 再补精炼标题。
      const currentSummary = conversationsRef.current.find((c) => c.id === conversationId)
      const currentTitle = currentSummary?.title ?? runtime.title
      if (
        !legacyMode &&
        !runtime.messages.some((m) => m.role === "user") &&
        (!currentTitle || currentTitle === "新对话")
      ) {
        const optimisticTitle = provisionalTitle(text)
        setConversations((prev) =>
          prev.map((c) => (c.id === conversationId ? { ...c, title: optimisticTitle } : c))
        )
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

      patchRuntime(conversationId, (rt) => ({
        ...rt,
        messages: [...rt.messages, userMessage, assistantMessage],
        streaming: true,
      }))

      const controller = new AbortController()
      abortRef.current[conversationId] = controller

      try {
        for await (const event of streamChat(
          text,
          controller.signal,
          legacyMode ? undefined : conversationId
        )) {
          if (event.event === "done") {
            continue
          }
          if (event.event === "title") {
            try {
              const payload = JSON.parse(event.data) as { title?: unknown }
              if (typeof payload?.title === "string" && payload.title.trim()) {
                const nextTitle = payload.title.trim()
                setConversations((prev) =>
                  prev.map((c) => (c.id === conversationId ? { ...c, title: nextTitle } : c))
                )
              }
            } catch {
              // 忽略坏帧，不阻塞正文流。
            }
            continue
          }
          let payload: unknown = null
          try {
            payload = JSON.parse(event.data)
          } catch {
            continue
          }
          // 服务端若带 conversation_id，只把属于本会话的事件写进本会话（防串流）。
          if (payload && typeof payload === "object") {
            const eventConversation = (payload as { conversation_id?: unknown })
              .conversation_id
            if (
              typeof eventConversation === "string" &&
              eventConversation !== conversationId &&
              !legacyMode
            ) {
              continue
            }
          }
          patchMessage(conversationId, assistantId, (message) =>
            applyChatEvent(message, event.event, payload)
          )
        }
      } catch (err) {
        if (!controller.signal.aborted) {
          const message =
            err instanceof Error ? err.message : "连接失败，请检查 Iris 服务是否正在运行。"
          patchMessage(conversationId, assistantId, (m) => ({ ...m, error: message }))
        }
      } finally {
        const aborted = controller.signal.aborted
        patchRuntime(conversationId, (rt) => ({
          ...rt,
          streaming: false,
          messages: rt.messages.flatMap((message) => {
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
          }),
        }))
        delete abortRef.current[conversationId]
        // 拿到 done 事件后刷新状态（contextId / 会话元数据可能变化）。
        void refreshConversationList()
      }
    },
    [legacyMode, patchMessage, patchRuntime, runtimes, refreshConversationList]
  )

  // ---- 会话切换与新建 -------------------------------------------------------
  const switchConversation = useCallback(
    async (id: string) => {
      const existing = runtimes[id]
      const summary = conversations.find((c) => c.id === id)
      if (!existing || summary?.origin === "peer") {
        // 未缓存时建空缓存；对端会话每次点入都从服务端拉最新快照（服务端在跑推理）。
        if (!existing && summary) {
          setRuntimes((prev) => ({
            ...prev,
            [id]: emptyRuntime(id, summary.agent_ref, summary.title),
          }))
        }
        try {
          const snapshot = await getConversation(id)
          setRuntimes((prev) => {
            const rt = prev[id]
            if (!rt) return prev
            return {
              ...prev,
              [id]: {
                ...rt,
                title: snapshot.title || rt.title,
                agent_ref: snapshot.agent_ref || rt.agent_ref,
                context_id: snapshot.context_id ?? rt.context_id,
                task_id: snapshot.task_id ?? rt.task_id,
                messages: normalizeRestoredMessages(snapshot.messages ?? [], {
                  live: summary?.origin === "peer",
                }),
              },
            }
          })
        } catch {
          // 快照未就绪时保留已有缓存，不阻塞切换。
        }
      }
      setCurrentId(id)
    },
    [conversations, runtimes]
  )

  const newConversation = useCallback(
    async (agentRef: string) => {
      try {
        const created = await createConversation({ agent_ref: agentRef })
        setRuntimes((prev) => ({
          ...prev,
          [created.id]: {
            ...emptyRuntime(created.id, created.agent_ref ?? agentRef, created.title),
            context_id: created.context_id ?? null,
            task_id: created.task_id ?? null,
          },
        }))
        setCurrentId(created.id)
        void refreshConversationList()
        flash("已新建会话")
      } catch (err) {
        flash(err instanceof Error ? err.message : "新建会话失败。")
      }
    },
    [flash, refreshConversationList]
  )

  const handleSetArchived = useCallback(
    async (id: string, archived: boolean) => {
      // 乐观更新列表，归档立即生效、无二次确认。
      setConversations((prev) => prev.map((c) => (c.id === id ? { ...c, archived } : c)))
      try {
        await patchConversation(id, { archived })
        void refreshConversationList()
        if (archived && currentIdRef.current === id) {
          const nextId = nextUnarchivedConversationId(conversationsRef.current, id)
          if (nextId) {
            await switchConversation(nextId)
          } else {
            // 所有会话都被归档时，开一条干净的新会话承接主界面。
            await newConversation(LOCAL_IRIS_REF)
          }
        }
        flash(archived ? "会话已归档，可在左下角「归档会话」查看" : "已取消归档")
      } catch (err) {
        await refreshConversationList()
        flash(err instanceof Error ? err.message : "归档操作失败。")
      }
    },
    [flash, newConversation, refreshConversationList, switchConversation]
  )

  // ---- 取消 / 审批 / 清空 / 归档 / 策略 ------------------------------------
  const stopStreaming = useCallback(async () => {
    const conversationId = currentIdRef.current
    try {
      await cancelChat(legacyMode ? undefined : conversationId)
    } catch {
      // 取消失败时也停止本地读取。
    }
    abortRef.current[conversationId]?.abort()
  }, [legacyMode])

  const handleApproval = useCallback(
    async (tool: ToolPart, decision: Decision) => {
      const approvalId = tool.approval?.id
      if (!approvalId) {
        return
      }
      const conversationId = currentIdRef.current
      try {
        // 先确认后端接受了审批，再改本地状态；失败时不写乐观结论，审批闸口保持可重试。
        await postApproval(approvalId, decision)
        patchRuntime(conversationId, (rt) => ({
          ...rt,
          messages: rt.messages.map((message) => ({
            ...message,
            parts: setApprovalDecision(message.parts, approvalId, decision),
          })),
        }))
      } catch (err) {
        flash(err instanceof Error ? err.message : "审批提交失败。")
        throw err
      }
    },
    [flash, patchRuntime]
  )

  const [resetConfirmOpen, setResetConfirmOpen] = useState(false)
  const handleReset = useCallback(() => setResetConfirmOpen(true), [])

  const executeReset = useCallback(async () => {
    setResetConfirmOpen(false)
    const conversationId = currentIdRef.current
    abortRef.current[conversationId]?.abort()
    try {
      if (legacyMode) {
        await resetSession()
      } else {
        await resetConversation(conversationId)
      }
      patchRuntime(conversationId, (rt) => ({
        ...rt,
        streaming: false,
        context_id: null,
        task_id: null,
        messages: [],
      }))
      await reload()
    } catch (err) {
      flash(err instanceof Error ? err.message : "清空失败。")
    }
  }, [flash, legacyMode, patchRuntime, reload])

  const handleArchive = useCallback(async () => {
    try {
      const conversationId = currentIdRef.current
      await archiveTopic(legacyMode ? undefined : conversationId)
      // 归档后会话清空：后端重置了会话，这里也清掉屏上的消息。
      patchRuntime(conversationId, (rt) => ({ ...rt, messages: [] }))
      flash("当前话题已归档，会话已清空。")
      await reload()
    } catch (err) {
      flash(err instanceof Error ? err.message : "归档失败。")
    }
  }, [flash, legacyMode, patchRuntime, reload])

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

  const currentAgentRef = current?.agent_ref ?? LOCAL_IRIS_REF
  const messages = current?.messages ?? []

  const toggleSidebar = useCallback(() => {
    setSidebarOpen((prev) => {
      const next = !prev
      try {
        window.localStorage.setItem("iris.sidebar.open", next ? "1" : "0")
      } catch {
        // localStorage 不可用时仅保留内存状态。
      }
      return next
    })
  }, [])

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "b") {
        event.preventDefault()
        toggleSidebar()
      }
    }
    window.addEventListener("keydown", onKeyDown)
    return () => window.removeEventListener("keydown", onKeyDown)
  }, [toggleSidebar])

  const currentSummary = conversations.find((c) => c.id === currentId)
  const firstPendingConversation = conversations.find(
    (c) => (c.pending_approvals ?? 0) > 0
  )
  const pendingApprovalTotal = conversations.reduce(
    (sum, c) => sum + (c.pending_approvals ?? 0),
    0
  )

  const currentAgentLabel = describeAgent(agents, currentAgentRef)

  const handleGenerativeAction = useCallback(
    (action: GenerativeAction) => {
      if (action.type === "send_message") {
        void sendMessage(action.text)
        return
      }
      if (action.type === "switch_agent") {
        const found = conversations.find(
          (c) => c.origin !== "peer" && c.agent_ref === action.agent_ref
        )
        if (found) void switchConversation(found.id)
        else void newConversation(action.agent_ref)
      }
    },
    [sendMessage, conversations, switchConversation, newConversation]
  )

  return (
    <TooltipProvider>
      <div className="iris-shell relative flex h-dvh w-full flex-col overflow-hidden text-foreground">
        <TopBar
          loadFailed={loadFailed}
          agentSlot={
            <div className="agent-slot flex min-w-0 items-center gap-1.5">
              <Button
                aria-expanded={sidebarOpen}
                aria-label={sidebarOpen ? "收起侧边栏" : "展开侧边栏"}
                className="size-action shrink-0 rounded-md p-0 text-muted-foreground hover:text-foreground"
                onClick={toggleSidebar}
                size="icon-sm"
                title={sidebarOpen ? "收起侧边栏 (Ctrl+B)" : "展开侧边栏 (Ctrl+B)"}
                type="button"
                variant="ghost"
              >
                <PanelLeft className="size-4" strokeWidth={1.6} />
              </Button>
              <Button
                className="!h-7 min-w-0 max-w-[210px] shrink gap-2 rounded-md px-2 text-xs font-medium text-foreground hover:bg-muted/70"
                aria-expanded={sidebarOpen}
                onClick={toggleSidebar}
                title={`当前智能体：${currentAgentLabel.name}`}
                type="button"
                variant="ghost"
              >
                <AgentAvatar icon={currentAgentLabel.agent?.icon} size="xs" />
                <span className="truncate leading-none">{currentAgentLabel.name}</span>
                <Badge className="h-[18px] shrink-0 rounded-[4px] border-border/50 bg-muted/60 px-1.5 text-[10px] font-normal leading-none text-muted-foreground" variant="outline">
                  {currentAgentLabel.badge}
                </Badge>
              </Button>
            </div>
          }
          approvalSlot={
            pendingApprovalTotal > 0 && firstPendingConversation ? (
              <Button
                className="mr-1 h-action gap-1.5 rounded-sm border-amber-500/25 bg-amber-500/[0.06] px-2.5 text-caption text-amber-700 hover:bg-amber-500/[0.10] dark:border-amber-400/25 dark:text-amber-300"
                onClick={() => void switchConversation(firstPendingConversation.id)}
                title={`跳转到 ${firstPendingConversation.title || "对端会话"} 处理工具审批`}
                type="button"
                variant="outline"
              >
                <span className="size-1.5 shrink-0 rounded-full bg-[#c28b45]" />
                待审批 {pendingApprovalTotal}
              </Button>
            ) : undefined
          }
          browserOpen={browserOpen}
          hasMessages={messages.length > 0}
          onArchive={handleArchive}
          onOpenPeers={() => setPeersOpen(true)}
          onOpenSettings={() => setDialogOpen(true)}
          onOpenTools={() => setToolsOpen(true)}
          onResetSession={handleReset}
          onToggleBrowser={() => setBrowserOpen((v) => !v)}
          state={state}
          streaming={streaming}
        />
        <SkinPreviewDock />

        <div
          className="relative z-10 flex min-h-0 flex-1 overflow-hidden"
        >
          {/* 左侧常驻「本机/远程 + 会话」侧栏：任何宽度下都在正常文档流中，绝不浮层遮挡会话 */}
          {sidebarOpen && (
            <aside className="relative z-10 flex session-rail min-w-0 shrink-0 flex-col border-r bg-sidebar">
              <AgentSidebar
                agents={agents}
                conversations={conversations}
                streamingIds={streamingIds}
                currentAgentRef={currentAgentRef}
                currentConversationId={currentId}
                onNewConversation={newConversation}
                onRefreshAgents={refreshAgents}
                onSelectConversation={switchConversation}
                onSetArchived={handleSetArchived}
              />
            </aside>
          )}
          <div className="workspace relative z-10 min-w-0 flex-1">
            <div className="split flex h-full w-full">
              {/* 主列：对话 + 输入框（浏览器收起时布局与原界面一致） */}
              <div className="chat-column relative flex min-h-0 min-w-0 flex-1 flex-col">
                {currentSummary?.origin === "peer" && (
                  <div className="app-column-inner shrink-0 pt-2 text-caption text-muted-foreground">
                    <div className="flex min-h-10 items-center justify-between gap-2 rounded-sm bg-muted px-3">
                      <span className="flex min-w-0 items-center gap-1.5 truncate">
                        <span className="size-1.5 shrink-0 rounded-full bg-primary" />
                        <span className="truncate">远程会话 · {currentSummary.peer_name || "已配对设备"}</span>
                      </span>
                      {currentSummary.running && (
                        <Button
                          className="h-5 shrink-0 px-1.5 text-caption text-destructive"
                          onClick={() => void stopStreaming()}
                          size="xs"
                          type="button"
                          variant="ghost"
                        >
                          取消任务
                        </Button>
                      )}
                    </div>
                  </div>
                )}
                {!current ? (
                  <div role="status" className="flex flex-1 flex-col items-center justify-center gap-2 text-muted-foreground">
                    {loadFailed ? (
                      <>
                        无法连接 Iris 服务
                        <Button onClick={() => void reload()} variant="outline">重新连接</Button>
                      </>
                    ) : "正在载入会话…"}
                  </div>
                ) : (
                  <>
                    <GenerativeUIProvider onAction={handleGenerativeAction}>
                      <ChatConversation
                        messages={messages}
                        onApproval={handleApproval}
                      />
                    </GenerativeUIProvider>

                    <Composer
                      model={state?.model}
                      onConfigure={() => setDialogOpen(true)}
                      empty={!messages.length}
                      onSuggestion={(text) => void sendMessage(text)}
                      onStop={() => void stopStreaming()}
                      onSubmit={(text) => void sendMessage(text)}
                      placeholder={
                        currentSummary?.origin === "peer"
                          ? "补充指令，仍按该设备的权限执行"
                          : undefined
                      }
                      streaming={streaming}
                    />
                  </>
                )}
              </div>

              {/* 右侧内嵌浏览器分栏：打开时才渲染，极细左边框与左侧会话分隔 */}
              {browserOpen && (
                <div className="browser-pane relative shrink-0">
                  <BrowserPanel
                    conversationId={
                      currentId === LEGACY_CONVERSATION_ID ? null : currentId
                    }
                    onClose={() => setBrowserOpen(false)}
                    onToast={flash}
                  />
                </div>
              )}
            </div>
          </div>
        </div>

        <Dialog onOpenChange={setResetConfirmOpen} open={resetConfirmOpen}>
          <DialogContent className="sm:max-w-[400px]">
            <DialogHeader>
              <DialogTitle>清空当前会话</DialogTitle>
              <DialogDescription>
                将停止任务并清空消息和上下文。其他会话和归档不变。
              </DialogDescription>
            </DialogHeader>
            <DialogFooter>
              <Button onClick={() => setResetConfirmOpen(false)} size="sm" type="button" variant="ghost">取消</Button>
              <Button onClick={() => void executeReset()} size="sm" type="button" variant="destructive">确认清空</Button>
            </DialogFooter>
          </DialogContent>
        </Dialog>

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

        <PeerDialog
          onOpenChange={setPeersOpen}
          onOpenPairingChange={setOpenPairing}
          onRefreshSessions={refreshPairingSessions}
          onToast={flash}
          open={peersOpen}
          openPairing={openPairing}
          pairingSessions={pairingSessions}
          tools={state?.tools ?? []}
        />

        {/* B 侧：有 responder 会话带 PIN 时自动弹窗展示配对码 */}
        <PairPinDialog
          onChanged={refreshPairingSessions}
          sessions={pairingSessions}
        />

        {notice && (
          <div role="status" className="iris-notice pointer-events-none fixed bottom-20 left-1/2 z-[60] max-w-[90%] wrap-anywhere -translate-x-1/2 rounded-lg border bg-popover px-3.5 py-2 text-xs text-foreground shadow-lg backdrop-blur">
            {notice}
          </div>
        )}
      </div>
    </TooltipProvider>
  )
}
