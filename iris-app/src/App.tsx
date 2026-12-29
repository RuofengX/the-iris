// Iris 主界面：顶栏 → 当前会话流（可右侧分栏内嵌浏览器）→ 输入框。
// 多会话状态按 conversation_id 分开存：切换只换正在看的会话，不中断其他会话的后台流。
// 带 `?window_role=conversation` 的副窗口走另一条根：仅渲染统一底层会话视图，不挂侧栏与浏览器。

import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import { AgentSidebar, describeAgent } from "@/components/sidebar"
import { AgentAvatar } from "@/components/agent-avatar"
import { PanelLeft } from "@/components/icons"
import { BrowserPanel } from "@/components/browser-panel"
import { A2uiWorkspace, useWorkspaceControllerSnapshot } from "@/components/a2ui-workspace"
import { useUiMode, syncUiStateFromServer } from "@/lib/a2ui/ui-mode-store"
import { getMainWorkspaceController } from "@/lib/a2ui/workspace-controller"
import type { WorkspaceWindowContextValue, StreamViewOptions } from "@/lib/a2ui/context"
import { computeUiUpdating } from "@/lib/a2ui/ui-update-status"
import { ChatConversation, type DelegateActions } from "@/components/conversation"
import { ContextSessionView } from "@/components/context-session-view"
import { detectNewBrowserOpen } from "@/lib/browser-auto"
import { sendContextChat } from "@/lib/api"
import { ConversationWindow } from "@/components/conversation-window"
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
  focusWindow,
  getAgents,
  getConversation,
  getPairingSessions,
  getState,
  getWorkspace,
  listConversations,
  openSessionWindow,
  patchConversation,
  postApproval,
  putPolicyActive,
  putPolicySet,
  resetConversation,
  streamChat,
} from "@/lib/api"
import {
  applyChatEvent,
  normalizeRestoredMessages,
  provisionalTitle,
  setApprovalDecision,
  settleStreamingParts,
} from "@/lib/stream"
import {
  resolveDelegateTarget,
  waitForDelegateContext,
  type SubagentRef,
} from "@/lib/delegate"
import { describeWindowOpenError, parseWindowTarget, shortContextId } from "@/lib/window-url"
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
  OpenWindowInfo,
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
  // 禁止鼠标侧键（后退 button=3 / 前进 button=4）触发 WebView 历史回退（如退回启动等待页）。
  useEffect(() => {
    const blockMouseNav = (event: MouseEvent) => {
      if (event.button === 3 || event.button === 4) {
        event.preventDefault()
        event.stopPropagation()
      }
    }
    window.addEventListener("mouseup", blockMouseNav, { capture: true })
    window.addEventListener("auxclick", blockMouseNav, { capture: true })
    return () => {
      window.removeEventListener("mouseup", blockMouseNav, { capture: true })
      window.removeEventListener("auxclick", blockMouseNav, { capture: true })
    }
  }, [])

  // 副窗口（?window_role=conversation）只渲染统一底层会话视图，不进入主窗口状态机；
  // 同样包一层 TooltipProvider：副窗口打开浏览器面板时内部按钮使用 Tooltip，缺 Provider 会直接崩溃卸载整棵树。
  const target = parseWindowTarget(window.location.search)
  if (target.role === "conversation") {
    return (
      <TooltipProvider>
        <ConversationWindow target={target} />
      </TooltipProvider>
    )
  }
  return <MainWorkspace />
}

/** 主窗口内嵌查看的底层子会话。 */
type ViewingSubagent = { agent_ref: string; context_id: string; title: string }

function MainWorkspace() {
  const { mode: uiMode, style: uiStyle } = useUiMode()
  const uiModeRef = useRef(uiMode)
  uiModeRef.current = uiMode
  const workspaceController = getMainWorkspaceController()
  const wsControllerSnap = useWorkspaceControllerSnapshot(workspaceController)

  // 主窗口常驻单一工作区控制器与 SSE 订阅（引用计数保证整个生命周期只有一条连接）：
  // 即使在 preset_compact 下也接收远端 mode/style/workspace 事件，切到 A2UI 无需刷新页面。
  useEffect(() => workspaceController.acquire(), [workspaceController])
  useEffect(() => {
    workspaceController.setStyle(uiStyle)
  }, [workspaceController, uiStyle])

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
  const [preferredBrowserInstance, setPreferredBrowserInstance] = useState<string | null>(null)
  const seenMainBrowserToolsRef = useRef<Set<string> | null>(null)
  const [sidebarOpen, setSidebarOpen] = useState<boolean>(() => {
    try {
      return window.localStorage.getItem("iris.sidebar.open") !== "0"
    } catch {
      return true
    }
  })
  // 侧栏宽度支持左右拖拽伸缩（200–520px，默认 292px，本地持久化；双击手柄复位）。
  const [sidebarWidth, setSidebarWidth] = useState<number>(() => {
    try {
      const raw = Number(window.localStorage.getItem("iris.sidebar.width"))
      return Number.isFinite(raw) && raw >= 200 && raw <= 520 ? raw : 292
    } catch {
      return 292
    }
  })
  const handleSidebarResizeStart = useCallback((event: React.PointerEvent<HTMLDivElement>) => {
    event.preventDefault()
    const handle = event.currentTarget
    const startX = event.clientX
    const startWidth = sidebarWidth
    try { handle.setPointerCapture(event.pointerId) } catch { /* 部分环境不支持时走 window 监听 */ }
    document.body.style.cursor = "col-resize"
    document.body.style.userSelect = "none"
    const onMove = (ev: PointerEvent) => {
      const next = Math.min(520, Math.max(200, Math.round(startWidth + (ev.clientX - startX))))
      setSidebarWidth(next)
    }
    const onEnd = () => {
      window.removeEventListener("pointermove", onMove)
      window.removeEventListener("pointerup", onEnd)
      window.removeEventListener("pointercancel", onEnd)
      document.body.style.cursor = ""
      document.body.style.userSelect = ""
      setSidebarWidth((finalW) => {
        try { window.localStorage.setItem("iris.sidebar.width", String(finalW)) } catch { /* 忽略 */ }
        return finalW
      })
    }
    window.addEventListener("pointermove", onMove)
    window.addEventListener("pointerup", onEnd)
    window.addEventListener("pointercancel", onEnd)
  }, [sidebarWidth])
  const [openPairing, setOpenPairing] = useState(false)
  const [pairingSessions, setPairingSessions] = useState<PairingSession[]>([])
  const [loadFailed, setLoadFailed] = useState(false)
  const [notice, setNotice] = useState<string | null>(null)

  /** 主工作台会话 id（GET /api/workspace 的 main_conversation_id）。 */
  const [mainConversationId, setMainConversationId] = useState<string | null>(null)
  /** 主窗口里临时嵌入查看的子会话；非空时主区域换成 ContextSessionView。 */
  const [viewingSubagent, setViewingSubagent] = useState<ViewingSubagent | null>(null)
  /** 已作为独立桌面窗口打开的会话（轮询刷新，用于侧栏「已打开窗口」）。 */
  const [openWindows, setOpenWindows] = useState<OpenWindowInfo[]>([])
  /** 已处理的 main 窗口指令最大 seq，防重复触发。 */
  const lastDirectiveSeqRef = useRef(0)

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
      syncUiStateFromServer({
        mode: next.ui?.mode ?? "preset_compact",
        style: next.ui?.a2ui_style,
        experimental: next.ui?.experimental ?? false,
      })
      if (typeof next.peer_open_pairing === "boolean") {
        setOpenPairing(next.peer_open_pairing)
      }
      const convList = await loadDirectory()
      // 工作区：首次进入优先打开主工作台（main_conversation_id）；拉取失败回退默认选择。
      const workspace = await getWorkspace().catch(() => null)
      if (workspace) {
        if (workspace.main_conversation_id) setMainConversationId(workspace.main_conversation_id)
        setOpenWindows(workspace.open_windows ?? [])
        for (const directive of workspace.window_directives ?? []) {
          if (directive.seq > lastDirectiveSeqRef.current) lastDirectiveSeqRef.current = directive.seq
        }
      }
      if (!initialised.current) {
        initialised.current = true
        if (convList && convList.length > 0) {
          // 优先主工作台；拉取失败或主工作台不存在时，回退默认选择逻辑：
          // 「我的会话」里未归档的最近会话，避免一进来跳到已归档或别人发起的会话。
          const mainMatch = workspace?.main_conversation_id
            ? convList.find((c) => c.id === workspace.main_conversation_id)
            : undefined
          const first =
            mainMatch ??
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
        // 模型输出中途输入：作为 steer 插话投递给当前正在运行的上下文（打断当前流并带着插话继续），不打断输入。
        const ctx = activeContextRef?.context_id
        if (ctx) {
          const agentRef = activeContextRef?.agent_ref || "local:iris"
          const optimistic: UiMessage = {
            id: `steer-local-${crypto.randomUUID()}`,
            role: "user",
            parts: [{ type: "text" as const, text }],
          }
          setRuntimes((prev) => {
            const rt = prev[conversationId]
            if (!rt) return prev
            return { ...prev, [conversationId]: { ...rt, messages: [...rt.messages, optimistic] } }
          })
          void sendContextChat(agentRef, ctx, text).catch((err) => flash(err instanceof Error ? err.message : "插话发送失败"))
        } else {
          flash("当前会话正在回复，稍后再试")
        }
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
        for await (const event of streamChat(text, conversationId, controller.signal)) {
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

  // ---- 工作区轮询：主工作台 id、已打开窗口与 main 窗口指令 -------------------------
  useEffect(() => {
    if (legacyMode) return
    let cancelled = false
    const tick = async () => {
      try {
        const workspace = await getWorkspace()
        if (cancelled || !workspace) return
        if (workspace.main_conversation_id) {
          setMainConversationId(workspace.main_conversation_id)
        }
        setOpenWindows(workspace.open_windows ?? [])
        const directives = workspace.window_directives ?? []
        for (const directive of directives) {
          if (directive.label !== "main") continue
          if (directive.seq <= lastDirectiveSeqRef.current) continue
          lastDirectiveSeqRef.current = directive.seq
          if (!directive.context_id || !directive.agent_ref) continue
          const found = conversationsRef.current.find(
            (c) => c.context_id === directive.context_id
          )
          if (found) {
            setViewingSubagent(null)
            void switchConversation(found.id)
          } else {
            setViewingSubagent({
              agent_ref: directive.agent_ref,
              context_id: directive.context_id,
              title: `子会话 ${shortContextId(directive.context_id)}`,
            })
          }
        }
      } catch {
        // 旧后端没有 /api/workspace：忽略，下一轮重试。
      }
    }
    void tick()
    const timer = window.setInterval(() => void tick(), 3000)
    return () => {
      cancelled = true
      window.clearInterval(timer)
    }
  }, [legacyMode, switchConversation])

  // ---- 取消 / 审批 / 清空 / 归档 / 策略 ------------------------------------
  const stopStreaming = useCallback(async () => {
    const conversationId = currentIdRef.current
    try {
      await cancelChat(conversationId)
    } catch {
      // 取消失败时也停止本地读取。
    }
    abortRef.current[conversationId]?.abort()
  }, [])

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
      // 统一按 conversation_id 清空（旧后端同样接受）；不再调已删除的 /api/session/reset。
      await resetConversation(conversationId)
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
  }, [flash, patchRuntime, reload])

  const handleArchive = useCallback(async () => {
    try {
      const conversationId = currentIdRef.current
      await archiveTopic(conversationId)
      // 存入长期记忆只写记忆档案，不清空当前会话的消息与上下文。
      flash("已存入长期记忆，当前会话保持不变。")
    } catch (err) {
      flash(err instanceof Error ? err.message : "存入长期记忆失败。")
    }
  }, [flash])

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

  // 模型在当前会话新调用 browser_open 时自动展开右侧浏览器并切到新建实例。
  useEffect(() => {
    if (seenMainBrowserToolsRef.current === null) {
      seenMainBrowserToolsRef.current = new Set()
      detectNewBrowserOpen(seenMainBrowserToolsRef.current, (messages ?? []) as never)
      return
    }
    if (!streaming) return
    const found = detectNewBrowserOpen(seenMainBrowserToolsRef.current, (messages ?? []) as never)
    if (found !== undefined) {
      if (found) setPreferredBrowserInstance(found)
      if (uiModeRef.current === "a2ui_responsive") {
        void workspaceController.setBrowserViewVisible(true, found ?? undefined)
      } else {
        setBrowserOpen(true)
      }
    }
  }, [messages, streaming, workspaceController])

  const toggleSidebar = useCallback(() => {
    if (uiModeRef.current === "a2ui_responsive") {
      // A2UI 全画板模式下侧栏是画布中的 SidebarView 组件，顶栏按钮直接控制其显隐。
      void workspaceController.setSidebarViewVisible(!workspaceController.hasSidebarView())
      return
    }
    setSidebarOpen((prev) => {
      const next = !prev
      try {
        window.localStorage.setItem("iris.sidebar.open", next ? "1" : "0")
      } catch {
        // localStorage 不可用时仅保留内存状态。
      }
      return next
    })
  }, [workspaceController])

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

  /** 当前主窗口正在看的底层上下文（主会话或内嵌子会话）。 */
  const activeContextRef = useMemo(() => {
    if (viewingSubagent) {
      return {
        agent_ref: viewingSubagent.agent_ref,
        context_id: viewingSubagent.context_id,
      }
    }
    const contextId = current?.context_id ?? currentSummary?.context_id ?? null
    if (!contextId) return null
    return { agent_ref: currentAgentRef, context_id: contextId }
  }, [current?.context_id, currentAgentRef, currentSummary?.context_id, viewingSubagent])

  /** 刷新已打开窗口列表（开窗/聚焦后）。 */
  const refreshWorkspace = useCallback(async () => {
    try {
      const ws = await getWorkspace()
      if (ws?.main_conversation_id) setMainConversationId(ws.main_conversation_id)
      if (ws) setOpenWindows(ws.open_windows ?? [])
    } catch {
      // 新后端未上线时忽略。
    }
  }, [])

  /** 为一条底层会话开副窗口；失败抛出带中文说明的错误（501 无头模式等）。 */
  const openWindowForContext = useCallback(
    async (agentRef: string, contextId: string) => {
      try {
        await openSessionWindow({ agent_ref: agentRef, context_id: contextId })
      } catch (err) {
        throw new Error(describeWindowOpenError(err))
      }
      void refreshWorkspace()
    },
    [refreshWorkspace]
  )

  /** 等待父会话里某张委派卡拿到 context_id（刚发起时点击「新窗口打开」）。 */
  const waitForDelegateInConversation = useCallback(
    (toolCallId: string) => {
      const conversationId = currentIdRef.current
      return waitForDelegateContext({
        toolCallId,
        poll: async () => {
          const snapshot = await getConversation(conversationId)
          return (snapshot.messages ?? []).flatMap((message) => message.parts)
        },
      })
    },
    []
  )

  /** 主窗口委派卡「新窗口打开」。 */
  const handleOpenDelegateWindow = useCallback(
    async (tool: ToolPart) => {
      const initial = resolveDelegateTarget(tool)
      if (initial.contextId) {
        await openWindowForContext(initial.agentRef, initial.contextId)
        return
      }
      const result = await waitForDelegateInConversation(tool.id)
      if (!result.ok) {
        throw new Error(
          result.reason === "timeout"
            ? "等待子会话超时，请稍后重试"
            : "本次委派已失败或取消"
        )
      }
      await openWindowForContext(result.agentRef, result.contextId)
    },
    [openWindowForContext, waitForDelegateInConversation]
  )

  const delegateActions = useMemo<DelegateActions>(
    () => ({
      onOpenWindow: handleOpenDelegateWindow,
      onView: ({ agentRef, contextId }) => {
        setViewingSubagent({
          agent_ref: agentRef,
          context_id: contextId,
          title: `子会话 ${shortContextId(contextId)}`,
        })
      },
    }),
    [handleOpenDelegateWindow]
  )

  /** 侧栏子代理「新窗口打开」：有 context_id 直接开；没有则等它建立。 */
  const handleOpenSubagentWindow = useCallback(
    async (ref: SubagentRef) => {
      if (ref.contextId) {
        await openWindowForContext(ref.agentRef, ref.contextId)
        return
      }
      const result = await waitForDelegateInConversation(ref.toolCallId)
      if (!result.ok) {
        throw new Error(
          result.reason === "timeout" ? "等待子会话超时" : "本次委派已失败或取消"
        )
      }
      await openWindowForContext(result.agentRef, result.contextId)
    },
    [openWindowForContext, waitForDelegateInConversation]
  )

  /** 历史会话行「新窗口打开」。 */
  const handleOpenConversationWindow = useCallback(
    async (conversation: ConversationSummary) => {
      if (!conversation.context_id) {
        throw new Error("该会话还没有可打开的上下文")
      }
      await openWindowForContext(conversation.agent_ref, conversation.context_id)
    },
    [openWindowForContext]
  )

  // 全局右键菜单的会话操作事件（由 SystemContextMenu 派发，当前窗口响应）。
  useEffect(() => {
    const onOpen = (event: Event) => {
      const id = (event as CustomEvent<{ conversationId?: string }>).detail?.conversationId
      if (id) void switchConversation(id)
    }
    const onOpenWin = (event: Event) => {
      const detail = (event as CustomEvent<{ agentRef?: string; contextId?: string }>).detail
      if (detail?.contextId) {
        void openWindowForContext(detail.agentRef || "local:iris", detail.contextId).catch((err) =>
          flash(err instanceof Error ? err.message : "无法打开新窗口")
        )
      }
    }
    const onArchive = (event: Event) => {
      const detail = (event as CustomEvent<{ conversationId?: string; archived?: boolean }>).detail
      if (detail?.conversationId && typeof detail.archived === "boolean") {
        void handleSetArchived(detail.conversationId, detail.archived).then(() => refreshConversationList())
      }
    }
    window.addEventListener("iris:ctx-open-conversation", onOpen)
    window.addEventListener("iris:ctx-open-conversation-window", onOpenWin)
    window.addEventListener("iris:ctx-set-archived", onArchive)
    return () => {
      window.removeEventListener("iris:ctx-open-conversation", onOpen)
      window.removeEventListener("iris:ctx-open-conversation-window", onOpenWin)
      window.removeEventListener("iris:ctx-set-archived", onArchive)
    }
  }, [switchConversation, openWindowForContext, handleSetArchived, refreshConversationList, flash])

  /** 主工作台入口：清掉内嵌子会话，回到主工作台会话。 */
  const effectiveMainId = mainConversationId ?? currentId
  const handleSelectMain = useCallback(() => {
    setViewingSubagent(null)
    if (!effectiveMainId) {
      flash("主工作台尚未就绪")
      return
    }
    void switchConversation(effectiveMainId)
  }, [effectiveMainId, flash, switchConversation])

  const handleFocusWindow = useCallback(
    async (label: string) => {
      try {
        await focusWindow(label)
      } catch (err) {
        flash(describeWindowOpenError(err))
      }
    },
    [flash]
  )

  const handleViewSubagent = useCallback(
    (ref: { agentRef: string; contextId: string; title?: string }) => {
      setViewingSubagent({
        agent_ref: ref.agentRef,
        context_id: ref.contextId,
        title: ref.title || `子会话 ${shortContextId(ref.contextId)}`,
      })
    },
    []
  )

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

  // ---- A2UI 主工作区窗口绑定上下文：全部绑定当前主窗口正在显示的会话身份 ----------
  const sendMessageRef = useRef(sendMessage)
  sendMessageRef.current = sendMessage
  const switchConversationRef = useRef(switchConversation)
  switchConversationRef.current = switchConversation

  const renderA2uiConversation = useCallback((streamView?: StreamViewOptions): React.ReactNode => {
    if (viewingSubagent) {
      const subKey = `${viewingSubagent.agent_ref}!${viewingSubagent.context_id}`
      return (
        <div key={subKey} className="relative flex min-h-0 min-w-0 flex-1 flex-col">
          <ContextSessionView
            agentRef={viewingSubagent.agent_ref}
            contextId={viewingSubagent.context_id}
            mainLabel={
              (conversations.find((c) => c.id === effectiveMainId)?.title ?? "").trim() ||
              "主工作台"
            }
            mode="embedded"
            onReturnToMain={() => setViewingSubagent(null)}
            onTitleChange={() => void refreshConversationList()}
            titleHint={viewingSubagent.title}
            onBrowserAutoOpen={(instanceId) => {
              if (instanceId) setPreferredBrowserInstance(instanceId)
              void workspaceController.setBrowserViewVisible(true, instanceId ?? undefined)
            }}
          />
        </div>
      )
    }
    return (
      <div key={currentId} className="relative flex min-h-0 min-w-0 flex-1 flex-col">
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
          <GenerativeUIProvider onAction={handleGenerativeAction}>
            <ChatConversation
              key={current.id}
              compactContext={activeContextRef}
              delegateActions={delegateActions}
              messages={messages}
              onApproval={handleApproval}
              streamView={streamView}
            />
          </GenerativeUIProvider>
        )}
      </div>
    )
  }, [
    viewingSubagent,
    effectiveMainId,
    conversations,
    refreshConversationList,
    workspaceController,
    currentId,
    currentSummary,
    current,
    loadFailed,
    reload,
    handleGenerativeAction,
    activeContextRef,
    delegateActions,
    messages,
    handleApproval,
  ])

  const renderA2uiBrowser = useCallback(
    (instanceId?: string): React.ReactNode => (
      <div className="flex min-h-0 min-w-0 w-full flex-1 flex-col [&>aside]:min-h-0">
        <BrowserPanel
          conversationId={currentId === LEGACY_CONVERSATION_ID ? null : currentId}
          ownerKey="main"
          preferredInstanceId={instanceId ?? preferredBrowserInstance}
          onClose={() => {
            void workspaceController.setBrowserViewVisible(false)
          }}
          onToast={flash}
        />
      </div>
    ),
    [currentId, preferredBrowserInstance, workspaceController, flash]
  )

  const renderA2uiSidebar = useCallback((): React.ReactNode => (
    <div className="flex h-full w-full min-w-0 flex-col overflow-hidden">
      <AgentSidebar
        agents={agents}
        conversations={conversations}
        contextRef={activeContextRef}
        viewingSubagent={viewingSubagent !== null}
        viewingSubagentKey={
          viewingSubagent
            ? `${viewingSubagent.agent_ref}!${viewingSubagent.context_id}`
            : null
        }
        streamingIds={streamingIds}
        currentAgentRef={currentAgentRef}
        currentConversationId={currentId}
        mainConversationId={effectiveMainId}
        openWindows={openWindows}
        onNewConversation={async (agentRef) => {
          setViewingSubagent(null)
          await newConversation(agentRef)
        }}
        onRefreshAgents={refreshAgents}
        onSelectConversation={async (id) => {
          setViewingSubagent(null)
          await switchConversation(id)
        }}
        onSelectMain={handleSelectMain}
        onFocusWindow={handleFocusWindow}
        onViewSubagent={handleViewSubagent}
        onOpenSubagentWindow={handleOpenSubagentWindow}
        onOpenConversationWindow={handleOpenConversationWindow}
        onSetArchived={handleSetArchived}
        onNotify={flash}
      />
    </div>
  ), [
    agents,
    conversations,
    activeContextRef,
    viewingSubagent,
    streamingIds,
    currentAgentRef,
    currentId,
    effectiveMainId,
    openWindows,
    newConversation,
    refreshAgents,
    switchConversation,
    handleSelectMain,
    handleFocusWindow,
    handleViewSubagent,
    handleOpenSubagentWindow,
    handleOpenConversationWindow,
    handleSetArchived,
    flash,
  ])

  const renderA2uiComposer = useCallback((opts?: { placeholder?: string }): React.ReactNode => {
    if (viewingSubagent) return null
    return (
      <div className="w-full shrink-0 border-t border-border/40 bg-background/90 px-3 pb-1.5 pt-1">
        <Composer
          model={state?.model}
          onConfigure={() => setDialogOpen(true)}
          empty={false}
          onSuggestion={(text) => void sendMessageRef.current(text)}
          onStop={() => void stopStreaming()}
          onSubmit={(text) => void sendMessageRef.current(text)}
          placeholder={
            opts?.placeholder ??
            (currentSummary?.origin === "peer"
              ? "补充指令，仍按该设备的权限执行"
              : undefined)
          }
          streaming={streaming}
        />
      </div>
    )
  }, [viewingSubagent, state?.model, currentSummary?.origin, stopStreaming, streaming])

  const uiUpdating = useMemo(
    () =>
      computeUiUpdating({
        messages,
        workspaceRevision: wsControllerSnap.revision,
        controllerLoading: wsControllerSnap.loading,
        hasSurface: Boolean(wsControllerSnap.surface),
        localUpdating: wsControllerSnap.updating,
      }),
    [
      messages,
      wsControllerSnap.revision,
      wsControllerSnap.loading,
      wsControllerSnap.surface,
      wsControllerSnap.updating,
    ]
  )

  const handleA2uiSwitchConversation = useCallback((conversationId: string) => {
    const found = conversationsRef.current.find(
      (c) => c.id === conversationId || c.context_id === conversationId
    )
    setViewingSubagent(null)
    void switchConversationRef.current(found?.id ?? conversationId)
  }, [])

  const handleA2uiOpenBrowserInstance = useCallback(
    (instanceId: string) => {
      if (instanceId) setPreferredBrowserInstance(instanceId)
      if (uiModeRef.current === "a2ui_responsive") {
        void workspaceController.setBrowserViewVisible(true, instanceId)
      } else {
        setBrowserOpen(true)
      }
    },
    [workspaceController]
  )

  const windowContext = useMemo<WorkspaceWindowContextValue>(
    () => ({
      agentRef: activeContextRef?.agent_ref ?? currentAgentRef,
      contextId: activeContextRef?.context_id ?? current?.context_id ?? currentSummary?.context_id ?? currentId,
      renderConversation: () => renderA2uiConversation(),
      renderBrowser: renderA2uiBrowser,
      renderSidebar: () => renderA2uiSidebar(),
      renderMessageStream: (opts) => renderA2uiConversation(opts),
      renderComposer: (opts) => renderA2uiComposer(opts),
      sendVisibleMessage: (text: string) => {
        void sendMessageRef.current(text)
      },
      switchConversation: handleA2uiSwitchConversation,
      openBrowserInstance: handleA2uiOpenBrowserInstance,
      openSettings: () => setDialogOpen(true),
      openTools: () => setToolsOpen(true),
    }),
    [
      activeContextRef,
      currentAgentRef,
      current?.context_id,
      currentSummary?.context_id,
      currentId,
      renderA2uiConversation,
      renderA2uiBrowser,
      renderA2uiSidebar,
      renderA2uiComposer,
      handleA2uiSwitchConversation,
      handleA2uiOpenBrowserInstance,
    ]
  )

  useEffect(() => {
    workspaceController.setWindowContext(windowContext)
  }, [workspaceController, windowContext])

  return (
    <TooltipProvider>
      <div className="iris-shell relative flex h-dvh w-full flex-col overflow-hidden text-foreground">
        <TopBar
          loadFailed={loadFailed}
          uiUpdating={uiUpdating}
          leadingSlot={
            <Button
              aria-expanded={uiMode === "a2ui_responsive" ? wsControllerSnap.hasSidebarView : sidebarOpen}
              aria-label={(uiMode === "a2ui_responsive" ? wsControllerSnap.hasSidebarView : sidebarOpen) ? "收起侧边栏" : "展开侧边栏"}
              className="topbar-sidebar-btn size-[26px] shrink-0 rounded-[5px] p-0 text-muted-foreground hover:text-foreground"
              onClick={toggleSidebar}
              size="icon-sm"
              title={((uiMode === "a2ui_responsive" ? wsControllerSnap.hasSidebarView : sidebarOpen) ? "收起侧边栏" : "展开侧边栏") + " (Ctrl+B)"}
              type="button"
              variant="ghost"
            >
              <PanelLeft className="size-[15px]" strokeWidth={1.6} />
            </Button>
          }
          agentSlot={
            <div className="agent-slot flex min-w-0 items-center gap-2">
              <AgentAvatar icon={currentAgentLabel.agent?.icon} size="xs" />
              <span className="min-w-0 truncate text-xs font-medium leading-4 text-foreground">
                {currentAgentLabel.name}
              </span>
              <Badge className="h-[18px] shrink-0 rounded-[4px] border-border/50 bg-muted/60 px-1.5 text-[10px] font-normal leading-none text-muted-foreground" variant="outline">
                {currentAgentLabel.badge}
              </Badge>
            </div>
          }
          approvalSlot={
            pendingApprovalTotal > 0 && firstPendingConversation ? (
              <Button
                className="h-[26px] gap-1.5 rounded-sm border-amber-500/25 bg-amber-500/[0.06] px-2.5 text-caption text-amber-700 hover:bg-amber-500/[0.10] dark:border-amber-400/25 dark:text-amber-300"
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
          browserOpen={uiMode === "a2ui_responsive" ? wsControllerSnap.hasBrowserView : browserOpen}
          hasMessages={messages.length > 0}
          onArchive={handleArchive}
          onOpenPeers={() => setPeersOpen(true)}
          onOpenSettings={() => setDialogOpen(true)}
          onOpenTools={() => setToolsOpen(true)}
          onResetSession={handleReset}
          onToggleBrowser={() => {
            if (uiMode === "a2ui_responsive") {
              void workspaceController.setBrowserViewVisible(
                !wsControllerSnap.hasBrowserView,
                preferredBrowserInstance ?? undefined
              )
            } else {
              setBrowserOpen((v) => !v)
            }
          }}
          state={state}
          streaming={streaming}
        />
        <SkinPreviewDock />

        <div
          className="relative z-10 flex min-h-0 flex-1 overflow-hidden"
        >
          {/* A2UI 全画板模式下侧栏由画布内 SidebarView 渲染；非 A2UI 模式保留固定侧栏 */}
          {sidebarOpen && uiMode !== "a2ui_responsive" && (
            <aside
              className="relative z-10 flex session-rail min-w-0 shrink-0 flex-col border-r bg-sidebar"
              style={{ width: sidebarWidth }}
            >
              {renderA2uiSidebar()}
              <div
                aria-label="拖动调整侧栏宽度，双击恢复默认"
                aria-orientation="vertical"
                className="group absolute inset-y-0 right-0 z-30 w-1.5 cursor-col-resize touch-none select-none"
                onDoubleClick={() => {
                  setSidebarWidth(292)
                  try { window.localStorage.removeItem("iris.sidebar.width") } catch { /* 忽略 */ }
                }}
                onPointerDown={handleSidebarResizeStart}
                role="separator"
                title="左右拖动调整侧栏宽度（双击复位 292px）"
              >
                <span className="mx-auto block h-full w-px bg-transparent transition-colors group-hover:bg-[#5b8def]" />
              </div>
            </aside>
          )}
          <div className="workspace relative z-10 min-w-0 flex-1">
            <div className="split flex h-full w-full">
              {/* 主列：A2UI 工作区（响应式）或原固定对话 + 输入框（预设紧凑） */}
              <div className="chat-column relative flex min-h-0 min-w-0 flex-1 flex-col">
                {uiMode === "a2ui_responsive" ? (
                  <A2uiWorkspace controller={workspaceController} windowContext={windowContext} />
                ) : (
                <>
                {viewingSubagent ? (
                  <ContextSessionView
                    agentRef={viewingSubagent.agent_ref}
                    contextId={viewingSubagent.context_id}
                    mainLabel={
                      (conversations.find((c) => c.id === effectiveMainId)?.title ?? "").trim() ||
                      "主工作台"
                    }
                    mode="embedded"
                    onReturnToMain={() => setViewingSubagent(null)}
                    onTitleChange={() => void refreshConversationList()}
                    titleHint={viewingSubagent.title}
                  />
                ) : (
                  <>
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
                        compactContext={activeContextRef}
                        delegateActions={delegateActions}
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
                  </>
                )}
                </>
                )}
              </div>

              {/* 右侧内嵌浏览器分栏：仅预设紧凑模式固定挂载；A2UI 模式由工作区 BrowserView 渲染 */}
              {uiMode !== "a2ui_responsive" && browserOpen && (
                <div className="browser-pane relative shrink-0">
                  <BrowserPanel
                    conversationId={
                      currentId === LEGACY_CONVERSATION_ID ? null : currentId
                    }
                    ownerKey="main"
                    preferredInstanceId={preferredBrowserInstance}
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
