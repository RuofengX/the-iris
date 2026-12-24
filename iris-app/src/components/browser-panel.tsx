// 主窗口内嵌浏览器面板：实例选择 + 标签栏 + 地址栏 + 实时画面（WebSocket 推送）
// + 锁定/解锁输入状态机（严格按 docs/prd/browser.md 6.4）。
//
// 锁定态下绝不往 /api/browser/input 发任何事件；解锁点击只调 /control，不穿透网页。

import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type CompositionEvent as ReactCompositionEvent,
  type KeyboardEvent as ReactKeyboardEvent,
  type MouseEvent as ReactMouseEvent,
  type WheelEvent as ReactWheelEvent,
} from "react"
import {
  ArrowRightIcon,
  ExternalLinkIcon,
  LockIcon,
  MonitorIcon,
  PlusIcon,
  XIcon,
} from "@/components/icons"
import { Button } from "@/components/ui/button"
import { InputGroup, InputGroupAddon, InputGroupButton, InputGroupInput } from "@/components/ui/input-group"
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip"
import {
  browserActivateTab,
  browserCloseTab,
  browserControl,
  browserFocus,
  browserInput,
  browserNavigate,
  browserNewTab,
  getBrowserInstance,
  getBrowserInstances,
  getBrowserTicket,
  openBrowser,
  type BrowserInputEvent,
  type BrowserInputPayload,
} from "@/lib/api"
import { cn } from "@/lib/utils"
import type { BrowserInstance, BrowserTab } from "@/lib/types"

export type BrowserPanelProps = {
  conversationId: string | null
  onToast: (text: string) => void
  onClose: () => void
}

const LOCKED_OVERLAY_TEXT = "当前窗口已锁定 · 点击解锁"

const MOUSE_BUTTONS: Record<number, "left" | "right" | "middle"> = {
  0: "left",
  1: "middle",
  2: "right",
}

export function BrowserPanel({ conversationId, onToast, onClose }: BrowserPanelProps) {
  const [instances, setInstances] = useState<BrowserInstance[]>([])
  const [instanceId, setInstanceId] = useState<string | null>(null)
  const [instance, setInstance] = useState<BrowserInstance | null>(null)
  const [address, setAddress] = useState("")
  const [busy, setBusy] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)

  // 画面与输入相关引用。
  const canvasRef = useRef<HTMLCanvasElement | null>(null)
  const lockButtonRef = useRef<HTMLButtonElement | null>(null)
  const imeRef = useRef<HTMLTextAreaElement | null>(null)
  const addressFocusedRef = useRef(false)
  const videoSizeRef = useRef<{ width: number; height: number }>({ width: 0, height: 0 })
  const viewTokenRef = useRef<string | null>(null)
  const wsRef = useRef<WebSocket | null>(null)
  const lastMoveRef = useRef(0)
  const lastInputErrorAtRef = useRef(0)

  const inputState = instance?.input_state === "unlocked" ? "unlocked" : "locked"
  const activeTab = useMemo(
    () => instance?.tabs?.find((t) => t.active) ?? instance?.tabs?.[0] ?? null,
    [instance]
  )

  // 当前 input_state 的实时值：供输入 handler 首行检查，避免闭包拿到旧状态。
  const inputStateRef = useRef(inputState)
  inputStateRef.current = inputState

  // ---- 实例列表（1.5 秒轮询）--------------------------------------------------
  const loadInstances = useCallback(async () => {
    const list = await getBrowserInstances()
    setInstances(list)
    setInstanceId((prev) => {
      if (prev && list.some((i) => i.instance_id === prev)) return prev
      return list[0]?.instance_id ?? null
    })
  }, [])

  useEffect(() => {
    void loadInstances()
    const timer = window.setInterval(() => void loadInstances(), 1500)
    return () => window.clearInterval(timer)
  }, [loadInstances])

  // ---- 当前实例详情（1.5 秒轮询，同步 input_state / tabs / url）-------------
  const loadInstance = useCallback(async (id: string) => {
    const detail = await getBrowserInstance(id)
    if (!detail) return
    setInstance(detail)
    setInstanceId(id)
    const tab = detail.tabs?.find((t) => t.active) ?? detail.tabs?.[0]
    if (tab && !addressFocusedRef.current) {
      setAddress(tab.url)
    }
  }, [])

  // 列表里拿到的快照先用上，避免切实例时画面空窗；轮询按 instanceId 稳定跑。
  const instancesRef = useRef<BrowserInstance[]>([])
  instancesRef.current = instances
  useEffect(() => {
    if (!instanceId) {
      setInstance(null)
      return
    }
    const snapshot = instancesRef.current.find((i) => i.instance_id === instanceId)
    if (snapshot) setInstance(snapshot)
    void loadInstance(instanceId)
    const timer = window.setInterval(() => void loadInstance(instanceId), 1500)
    return () => window.clearInterval(timer)
  }, [instanceId, loadInstance])

  // ---- 实时画面：先拿 ticket，再连 WebSocket ---------------------------------
  useEffect(() => {
    if (!instanceId) return
    let cancelled = false
    let retry: number | null = null

    const connect = async () => {
      if (cancelled) return
      try {
        const ticket = await getBrowserTicket(instanceId)
        if (cancelled) return
        if (!ticket?.ticket) return
        viewTokenRef.current = ticket.view_token ?? null
        const wsUrl = streamUrl(instanceId, ticket.ticket)
        const ws = new WebSocket(wsUrl)
        wsRef.current = ws
        ws.onmessage = (event) => {
          void handleStreamMessage(event.data, ws)
        }
        ws.onclose = () => {
          if (cancelled) return
          // 票据/连接失效后 1.5 秒重连，不断旧画面。
          retry = window.setTimeout(() => void connect(), 1500)
        }
        ws.onerror = () => {
          try {
            ws.close()
          } catch {
            // 忽略关闭异常。
          }
        }
      } catch {
        if (!cancelled) {
          retry = window.setTimeout(() => void connect(), 2000)
        }
      }
    }

    void connect()

    return () => {
      cancelled = true
      if (retry !== null) window.clearTimeout(retry)
      const ws = wsRef.current
      wsRef.current = null
      if (ws) {
        ws.onclose = null
        ws.onmessage = null
        try {
          ws.close()
        } catch {
          // 忽略关闭异常。
        }
      }
    }
  }, [instanceId, activeTab?.tab_id])

  const drawFrame = useCallback(
    async (bytes: Uint8Array, mime: string) => {
      const canvas = canvasRef.current
      if (!canvas) return
      try {
        const blob = new Blob([bytes as unknown as BlobPart], { type: mime })
        const bitmap = await createImageBitmap(blob)
        videoSizeRef.current = { width: bitmap.width, height: bitmap.height }
        const ctx = canvas.getContext("2d")
        if (!ctx) {
          bitmap.close()
          return
        }
        if (canvas.width !== bitmap.width || canvas.height !== bitmap.height) {
          canvas.width = bitmap.width
          canvas.height = bitmap.height
        }
        ctx.drawImage(bitmap, 0, 0)
        bitmap.close()
      } catch {
        // 损坏帧直接丢弃，下一帧继续。
      }
    },
    []
  )

  const handleStreamMessage = useCallback(
    async (data: unknown, ws: WebSocket) => {
      // 二进制帧：直接作为 JPEG/PNG 画面。
      if (data instanceof Blob) {
        const buffer = new Uint8Array(await data.arrayBuffer())
        await drawFrame(buffer, data.type || "image/jpeg")
        return
      }
      if (data instanceof ArrayBuffer) {
        await drawFrame(new Uint8Array(data), "image/jpeg")
        return
      }
      if (typeof data !== "string") return
      let parsed: unknown
      try {
        parsed = JSON.parse(data)
      } catch {
        return
      }
      if (typeof parsed !== "object" || parsed === null) return
      const frame = parsed as Record<string, unknown>
      const type = typeof frame.type === "string" ? frame.type : ""
      if (type === "screencast" || type === "frame") {
        const base64 = typeof frame.data === "string" ? frame.data : null
        if (!base64) return
        const bytes = decodeBase64(base64)
        if (bytes) await drawFrame(bytes, "image/jpeg")
        // 若服务端带 session_id，回一个 ack（不带的直接忽略）。
        if (typeof frame.session_id === "number" || typeof frame.session_id === "string") {
          try {
            ws.send(JSON.stringify({ type: "ack", session_id: frame.session_id }))
          } catch {
            // ack 失败不影响画面。
          }
        }
      }
    },
    [drawFrame]
  )

  // ---- 输入发送（只在 unlocked 态转发）---------------------------------------
  const sendInput = useCallback(
    (payload: BrowserInputEvent) => {
      // 首行硬检查：锁定态下绝不转发任何鼠标键盘事件。
      if (inputStateRef.current !== "unlocked") return
      if (!instanceId) return
      const send = (token: string | null) => {
        const body = {
          instance_id: instanceId,
          ...(activeTab?.tab_id ? { tab_id: activeTab.tab_id } : {}),
          ...(token ? { view_token: token } : {}),
          ...payload,
        } as BrowserInputPayload
        return browserInput(body)
      }
      void send(viewTokenRef.current).catch((err) => {
        const message = err instanceof Error ? err.message : String(err)
        // 401/403 多为票据过期：刷新一次票据再重试一次。
        if (/401|403|view_token|未授权|无效|过期/.test(message)) {
          void getBrowserTicket(instanceId)
            .then((ticket) => {
              viewTokenRef.current = ticket.view_token ?? null
              return send(viewTokenRef.current)
            })
            .catch((retryErr) => {
              setError(retryErr instanceof Error ? retryErr.message : "输入转发失败。")
            })
          return
        }
        // 409 表示已被后端重新锁定，刷新实例状态同步。
        if (/409|锁定/.test(message)) {
          void loadInstance(instanceId)
          return
        }
        // 其它错误显示真实原因（节流 3 秒，避免鼠标移动报错刷屏）。
        const now = Date.now()
        if (now - lastInputErrorAtRef.current > 3000) {
          lastInputErrorAtRef.current = now
          setError(`画面操作发送失败：${message}`)
        }
      })
    },
    [activeTab?.tab_id, instanceId, loadInstance]
  )

  const modifiersOf = useCallback((event: {
    altKey: boolean
    ctrlKey: boolean
    metaKey: boolean
    shiftKey: boolean
  }) => {
    return (
      (event.altKey ? 1 : 0) |
      (event.ctrlKey ? 2 : 0) |
      (event.metaKey ? 4 : 0) |
      (event.shiftKey ? 8 : 0)
    )
  }, [])

  const toVideoCoords = useCallback((event: ReactMouseEvent) => {
    const canvas = canvasRef.current
    if (!canvas || event.target !== canvas) return null
    const rect = canvas.getBoundingClientRect()
    const { width: videoW, height: videoH } = videoSizeRef.current
    const scaleX = rect.width > 0 ? (videoW || rect.width) / rect.width : 1
    const scaleY = rect.height > 0 ? (videoH || rect.height) / rect.height : 1
    const x = Math.round((event.clientX - rect.left) * scaleX)
    const y = Math.round((event.clientY - rect.top) * scaleY)
    return { x: Math.max(0, x), y: Math.max(0, y) }
  }, [])

  const handleStageClick = useCallback(
    async (event: ReactMouseEvent) => {
      if (inputStateRef.current === "unlocked") return
      // 这一次点击只做解锁，绝不穿透发给网页。
      event.stopPropagation()
      event.preventDefault()
      if (!instanceId || busy === "unlock") return
      setBusy("unlock")
      setError(null)
      try {
        await browserControl(instanceId, "unlock")
        inputStateRef.current = "unlocked"
        setInstance((prev) =>
          prev ? { ...prev, input_state: "unlocked" } : prev
        )
        // 解锁后把焦点交给隐藏输入框（事件冒泡到画面容器），键盘与 IME 立即可用。
        window.setTimeout(() => {
          imeRef.current?.focus()
        }, 0)
      } catch (err) {
        setError(err instanceof Error ? err.message : "解锁失败。")
      } finally {
        setBusy(null)
      }
    },
    [busy, instanceId]
  )

  const handleRelock = useCallback(async () => {
    if (!instanceId) return
    setBusy("lock")
    setError(null)
    try {
      await browserControl(instanceId, "lock")
      inputStateRef.current = "locked"
      setInstance((prev) => (prev ? { ...prev, input_state: "locked" } : prev))
      onToast("已重新锁定并交还模型。")
    } catch (err) {
      setError(err instanceof Error ? err.message : "锁定失败。")
    } finally {
      setBusy(null)
    }
  }, [instanceId, onToast])

  const handleMouseDown = useCallback(
    (event: ReactMouseEvent) => {
      if (inputStateRef.current !== "unlocked") return
      // 点画面时把键盘焦点收回面板，保证后续敲键能收到。
      event.preventDefault()
      imeRef.current?.focus()
      const coords = toVideoCoords(event)
      if (!coords) return
      const { x, y } = coords
      sendInput({
        kind: "mouse",
        event_type: "mousePressed",
        x,
        y,
        button: MOUSE_BUTTONS[event.button] ?? "left",
        click_count: 1,
        modifiers: modifiersOf(event),
      })
    },
    [sendInput, toVideoCoords, modifiersOf]
  )

  const handleMouseUp = useCallback(
    (event: ReactMouseEvent) => {
      if (inputStateRef.current !== "unlocked") return
      const coords = toVideoCoords(event)
      if (!coords) return
      const { x, y } = coords
      sendInput({
        kind: "mouse",
        event_type: "mouseReleased",
        x,
        y,
        button: MOUSE_BUTTONS[event.button] ?? "left",
        click_count: 1,
        modifiers: modifiersOf(event),
      })
    },
    [sendInput, toVideoCoords, modifiersOf]
  )

  const handleMouseMove = useCallback(
    (event: ReactMouseEvent) => {
      if (inputStateRef.current !== "unlocked") return
      // 限制为 ~30fps，避免鼠标移动把事件队列堆滞。
      const now = performance.now()
      if (now - lastMoveRef.current < 33) return
      lastMoveRef.current = now
      const coords = toVideoCoords(event)
      if (!coords) return
      const { x, y } = coords
      sendInput({ kind: "mouse", event_type: "mouseMoved", x, y })
    },
    [sendInput, toVideoCoords]
  )

  const handleWheel = useCallback(
    (event: ReactWheelEvent) => {
      if (inputStateRef.current !== "unlocked") return
      event.preventDefault()
      const coords = toVideoCoords(event)
      if (!coords) return
      const { x, y } = coords
      sendInput({
        kind: "mouse",
        event_type: "mouseWheel",
        x,
        y,
        delta_x: Math.round(event.deltaX),
        delta_y: Math.round(event.deltaY),
        modifiers: modifiersOf(event),
      })
    },
    [sendInput, toVideoCoords, modifiersOf]
  )

  const handleKeyDown = useCallback(
    (event: ReactKeyboardEvent) => {
      if (inputStateRef.current !== "unlocked") return
      // 网页使用 Tab 自行导航；F6 返回浏览器工具栏，避免键盘焦点困在画面内。
      if (event.key === "F6") {
        event.preventDefault()
        lockButtonRef.current?.focus()
        return
      }
      // IME 合成期间不逐键发（含浏览器给的 Process / 229 键），等 compositionend 一次性发 text。
      if (event.nativeEvent.isComposing || event.key === "Process" || event.key === "Unidentified") {
        return
      }
      // 单字符可打印键交给 keydown 的 key/text（合成结束的整段文本另走 onCompositionEnd）。
      event.preventDefault()
      sendInput({
        kind: "key",
        event_type: "keyDown",
        key: event.key,
        code: event.code,
        modifiers: modifiersOf(event),
        ...(event.key.length === 1 && !event.ctrlKey && !event.metaKey
          ? { text: event.key }
          : {}),
      })
    },
    [sendInput, modifiersOf]
  )

  const handleKeyUp = useCallback(
    (event: ReactKeyboardEvent) => {
      if (inputStateRef.current !== "unlocked") return
      if (event.nativeEvent.isComposing || event.key === "Process" || event.key === "Unidentified") {
        return
      }
      event.preventDefault()
      sendInput({
        kind: "key",
        event_type: "keyUp",
        key: event.key,
        code: event.code,
        modifiers: modifiersOf(event),
      })
    },
    [sendInput, modifiersOf]
  )

  const handleCompositionEnd = useCallback(
    (event: ReactCompositionEvent<HTMLTextAreaElement>) => {
      if (inputStateRef.current !== "unlocked") return
      const text = event.data
      if (text) sendInput({ kind: "text", text })
      if (imeRef.current) imeRef.current.value = ""
    },
    [sendInput]
  )

  // ---- 面板操作：新建实例 / 标签 / 导航 / 弹出窗口 -------------------------
  const applyDetail = useCallback((detail: BrowserInstance | null) => {
    if (!detail) return
    setInstance(detail)
    const tab = detail.tabs?.find((t) => t.active) ?? detail.tabs?.[0]
    if (tab) setAddress(tab.url)
  }, [])

  async function handleOpenNew() {
    setBusy("open")
    setError(null)
    try {
      const created = await openBrowser({
        ...(conversationId ? { conversation_id: conversationId } : {}),
        url: "about:blank",
      })
      await loadInstances()
      if (created?.instance_id) {
        setInstanceId(created.instance_id)
        await loadInstance(created.instance_id)
      } else {
        onToast("已新建浏览器")
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : "新建浏览器失败。")
    } finally {
      setBusy(null)
    }
  }

  async function handleActivateTab(tab: BrowserTab) {
    if (!instanceId || tab.active) return
    setBusy(`tab-${tab.tab_id}`)
    try {
      applyDetail(await browserActivateTab(instanceId, tab.tab_id))
    } catch (err) {
      setError(err instanceof Error ? err.message : "切换标签失败。")
    } finally {
      setBusy(null)
    }
  }

  async function handleNewTab() {
    if (!instanceId) return
    setBusy("tab-new")
    try {
      applyDetail(await browserNewTab(instanceId, "about:blank"))
    } catch (err) {
      setError(err instanceof Error ? err.message : "新建标签失败。")
    } finally {
      setBusy(null)
    }
  }

  async function handleCloseTab(tabId: string) {
    if (!instanceId) return
    setBusy(`tab-close-${tabId}`)
    try {
      applyDetail(await browserCloseTab(instanceId, tabId))
    } catch (err) {
      setError(err instanceof Error ? err.message : "关闭标签失败。")
    } finally {
      setBusy(null)
    }
  }

  async function handleNavigate() {
    if (!instanceId || !activeTab || !address.trim()) return
    setBusy("navigate")
    setError(null)
    try {
      applyDetail(await browserNavigate(instanceId, activeTab.tab_id, address.trim()))
    } catch (err) {
      setError(err instanceof Error ? err.message : "导航失败。")
    } finally {
      setBusy(null)
    }
  }

  async function handleFocus() {
    if (!instanceId) return
    try {
      await browserFocus(instanceId)
      onToast("已尝试将原生窗口置前")
    } catch (err) {
      setError(err instanceof Error ? err.message : "弹出窗口失败。")
    }
  }

  return (
    <aside
      className="relative z-10 flex h-full w-full shrink-0 flex-col border-l border-border/60 bg-sidebar text-foreground"
      data-browser-panel
    >
      <div className="flex h-10 shrink-0 items-center gap-1.5 border-b border-border/50 px-2.5">
        <Select onValueChange={(value) => setInstanceId(value || null)} value={instanceId ?? ""}>
          <SelectTrigger aria-label="选择浏览器实例" className="h-7 min-w-0 flex-1 rounded-md px-2 text-xs leading-4" size="sm">
            <SelectValue placeholder="尚未打开浏览器" />
          </SelectTrigger>
          <SelectContent>
            {instances.map((item) => (
              <SelectItem key={item.instance_id} value={item.instance_id}>
                {item.title || item.instance_id.slice(0, 10)}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>

        <Tooltip>
          <TooltipTrigger asChild>
            <Button
              aria-label="新建浏览器"
              className="h-7! shrink-0 gap-1 rounded-md px-2.5 text-xs leading-4 has-[>svg]:px-2.5"
              disabled={busy === "open"}
              onClick={() => void handleOpenNew()}
              size="sm"
              type="button"
              variant="outline"
            >
              <PlusIcon className="size-3" strokeWidth={1.6} />
              新建
            </Button>
          </TooltipTrigger>
          <TooltipContent>新建浏览器实例</TooltipContent>
        </Tooltip>

        <Tooltip>
          <TooltipTrigger asChild>
            <Button
              aria-label="弹出窗口"
              className="size-7 shrink-0 rounded-[5px] p-0 text-muted-foreground"
              disabled={!instanceId}
              onClick={() => void handleFocus()}
              size="icon-sm"
              type="button"
              variant="ghost"
            >
              <ExternalLinkIcon className="size-3.5" strokeWidth={1.5} />
            </Button>
          </TooltipTrigger>
          <TooltipContent>将原生浏览器窗口置前</TooltipContent>
        </Tooltip>

        <Tooltip>
          <TooltipTrigger asChild>
            <Button
              aria-label="收起浏览器面板"
              className="size-7 shrink-0 rounded-[5px] p-0 text-muted-foreground"
              onClick={onClose}
              size="icon-sm"
              type="button"
              variant="ghost"
            >
              <XIcon className="size-3.5" strokeWidth={1.5} />
            </Button>
          </TooltipTrigger>
          <TooltipContent>收起浏览器面板</TooltipContent>
        </Tooltip>
      </div>

      {instanceId ? (
        <div className="flex min-h-0 flex-1 flex-col">
          {/* 常驻输入状态行：固定高度，锁定/解锁切换不引起标签栏与画面上下跳动。 */}
          <div
            className={cn(
              "flex h-9 shrink-0 items-center justify-between gap-2 border-b border-border/50 px-3",
              inputState === "unlocked" ? "bg-accent/60" : "bg-transparent"
            )}
            data-browser-input-state={inputState}
          >
            {inputState === "unlocked" ? (
              <span className="flex min-w-0 items-center gap-1.5 truncate text-caption text-muted-foreground">
                <span className="size-1.5 shrink-0 rounded-full bg-primary" />
                <span className="truncate">你正在操作</span>
              </span>
            ) : (
              <span className="flex min-w-0 items-center gap-1.5 truncate text-caption text-muted-foreground">
                <LockIcon className="size-3 shrink-0" strokeWidth={1.6} />
                <span className="truncate">已锁定</span>
              </span>
            )}
            {inputState === "unlocked" && (
              <Button
                ref={lockButtonRef}
                title="按 F6 将焦点移回此按钮"
                className="h-7 shrink-0 gap-1 rounded-[5px] px-2 text-caption leading-4 has-[>svg]:px-2"
                disabled={busy === "lock"}
                onClick={() => void handleRelock()}
                size="xs"
                type="button"
                variant="default"
              >
                <LockIcon className="size-3" strokeWidth={1.6} />
                {busy === "lock" ? "锁定中…" : "重新锁定并交还模型"}
              </Button>
            )}
          </div>

          {/* 标签栏 */}
          <div className="flex h-9 shrink-0 items-center gap-1 overflow-x-auto border-b border-border/55 px-2.5 [scrollbar-width:none]">
            {(instance?.tabs ?? []).map((tab, index) => (
              <div
                className={cn(
                  "browser-tab group flex h-7 min-w-24 max-w-40 shrink items-center gap-0.5 rounded-[5px] border pr-1 pl-2 transition-[background-color,color,border-color] duration-150",
                  tab.active
                    ? "selected"
                    : "border-transparent text-muted-foreground hover:bg-muted/50 hover:text-foreground"
                )}
                key={tab.tab_id}
              >
                <Button
                  aria-pressed={tab.active}
                  className="h-full min-w-0 flex-1 justify-start rounded-none px-0 text-caption font-normal leading-4 hover:bg-transparent"
                  onClick={() => void handleActivateTab(tab)}
                  title={tab.url || tab.title}
                  type="button"
                  variant="ghost"
                >
                  <span className="truncate leading-4">{tab.title?.trim() || `标签 ${index + 1}`}</span>
                </Button>
                <Button
                  aria-label={`关闭标签 ${index + 1}`}
                  className={cn(
                    "browser-tab-close size-5 shrink-0 rounded-[4px] p-0 text-muted-foreground transition-colors duration-150 hover:text-foreground",
                    tab.active ? "opacity-100" : "opacity-0"
                  )}
                  disabled={busy === `tab-close-${tab.tab_id}`}
                  onClick={(event) => {
                    event.stopPropagation()
                    void handleCloseTab(tab.tab_id)
                  }}
                  size="icon-xs"
                  type="button"
                  variant="ghost"
                >
                  <XIcon className="size-3" strokeWidth={1.8} />
                </Button>
              </div>
            ))}
            <Button
              aria-label="新建标签"
              className="size-6 shrink-0 rounded-[5px] p-0 text-muted-foreground"
              disabled={busy === "tab-new"}
              onClick={() => void handleNewTab()}
              size="icon-xs"
              title="新建标签"
              type="button"
              variant="ghost"
            >
              <PlusIcon className="size-3.5" strokeWidth={1.5} />
            </Button>
          </div>

          {/* 地址栏 */}
          <div className="flex shrink-0 items-center border-b border-border/55 bg-card/50 px-2.5 py-1.5">
            <InputGroup className="h-7 rounded-md">
              <InputGroupInput
                aria-label="地址栏"
                autoComplete="off"
                className="font-mono text-xs"
                onBlur={() => {
                  addressFocusedRef.current = false
                }}
                onChange={(event) => setAddress(event.target.value)}
                onFocus={() => {
                  addressFocusedRef.current = true
                }}
                onKeyDown={(event) => {
                  if (event.key === "Enter") void handleNavigate()
                }}
                placeholder="https://example.com"
                value={address}
              />
              <InputGroupAddon align="inline-end" className="py-0 pr-1">
                <InputGroupButton
                  aria-label="前往"
                  className="size-5 rounded-[4px] p-0"
                  disabled={!activeTab || busy === "navigate" || !address.trim()}
                  onClick={() => void handleNavigate()}
                  size="icon-xs"
                  type="button"
                  variant="ghost"
                >
                  <ArrowRightIcon className="size-3" strokeWidth={1.6} />
                </InputGroupButton>
              </InputGroupAddon>
            </InputGroup>
          </div>

          {error && (
            <div className="flex shrink-0 items-center justify-between gap-2 border-b border-destructive/25 bg-destructive/[0.05] px-2.5 py-1 text-caption text-destructive">
              <span role="alert" title={error} className="min-w-0 truncate">{error}</span>
              <Button
                aria-label="关闭错误提示"
                className="size-5 shrink-0 rounded-[4px] p-0 hover:text-destructive"
                onClick={() => setError(null)}
                size="icon-xs"
                type="button"
                variant="ghost"
              >
                <XIcon className="size-3" strokeWidth={1.6} />
              </Button>
            </div>
          )}

          {/* 画面区域：canvas + 锁定遮罩 + 隐藏 IME 输入框 */}
          <div
            className="relative min-h-0 flex-1 overflow-hidden bg-muted/25 outline-none"
            onKeyDown={handleKeyDown}
            onKeyUp={handleKeyUp}
            onMouseDown={handleMouseDown}
            onMouseMove={handleMouseMove}
            onMouseUp={handleMouseUp}
            onWheel={handleWheel}
            tabIndex={inputState === "locked" ? -1 : 0}
          >
            <canvas
              className="absolute inset-0 m-auto block max-h-full max-w-full"
              ref={canvasRef}
            />

            {/* 锁定态：画面常显清晰零遮挡；仅鼠标移入或键盘聚焦时浮现解锁提示，点击按钮只解锁不穿透网页 */}
            {inputState === "locked" && (
              <button
                type="button"
                aria-label="当前窗口已锁定，点击解锁"
                onClick={(event) => void handleStageClick(event)}
                className="browser-lock group absolute inset-0 z-10 flex items-center justify-center cursor-pointer rounded-none bg-transparent p-4 backdrop-blur-none [backdrop-filter:none]"
              >
                <span
                  aria-hidden="true"
                  className="pointer-events-none absolute top-2.5 right-2.5 rounded-md border border-border/60 bg-popover/90 px-2 py-0.5 text-caption leading-4 text-muted-foreground opacity-0 transition-opacity duration-150 group-hover:opacity-100 group-[:hover]:opacity-100 group-focus:opacity-100 group-focus-visible:opacity-100"
                >
                  已锁定
                </span>
                <span className="pointer-events-none flex max-w-full flex-col items-center gap-1.5 rounded-md border border-border/70 bg-popover px-3.5 py-2.5 text-center opacity-0 shadow-none! backdrop-blur-none [backdrop-filter:none]! transition-opacity! duration-150 group-hover:opacity-100 group-[:hover]:opacity-100 group-focus:opacity-100 group-focus-visible:opacity-100 group-hover:shadow-md! group-[:hover]:shadow-md!">
                  <LockIcon className="size-4 shrink-0 text-primary" strokeWidth={1.5} />
                  <span className="text-caption font-medium text-foreground">
                    {busy === "unlock" ? "解锁中…" : LOCKED_OVERLAY_TEXT}
                  </span>
                </span>
              </button>
            )}

            {/* 解锁态的隐藏 IME 输入框：捕获中文合成，compositionend 一次性发送。 */}
            <textarea
              aria-label="向网页输入文字，按 F6 返回工具栏"
              className="pointer-events-none absolute bottom-0 left-0 h-px w-px resize-none border-0 bg-transparent opacity-0 outline-none"
              onCompositionEnd={handleCompositionEnd}
              ref={imeRef}
              tabIndex={-1}
            />
          </div>
        </div>
      ) : (
        <div className="flex min-h-0 flex-1 items-center justify-center px-4 py-8 text-center">
          <div className="flex flex-col items-center">
            <MonitorIcon className="size-[22px] text-muted-foreground/60" strokeWidth={1.5} />
            <p className="mt-2.5 text-xs leading-4 text-muted-foreground">
              {error ? "浏览器暂不可用" : "尚未打开浏览器"}
            </p>
            {error && (
              <p className="mt-1.5 max-w-xs text-caption leading-4 text-destructive">{error}</p>
            )}
            <Button
              className="browser-empty-action mt-3.5 h-7! gap-1 rounded-md px-3 text-xs leading-4 has-[>svg]:px-3"
              disabled={busy === "open"}
              onClick={() => void handleOpenNew()}
              size="sm"
              type="button"
              variant="default"
            >
              <PlusIcon className="size-3" strokeWidth={1.6} />
              新建浏览器
            </Button>
          </div>
        </div>
      )}
    </aside>
  )
}

/** 把当前页同源 host 的 /api 转成 ws/wss 地址。 */
function streamUrl(instanceId: string, ticket: string): string {
  const proto = window.location.protocol === "https:" ? "wss:" : "ws:"
  const host = window.location.host
  const params = new URLSearchParams({ instance_id: instanceId, ticket })
  return `${proto}//${host}/api/browser/stream?${params.toString()}`
}

function decodeBase64(input: string): Uint8Array | null {
  try {
    const clean = input.includes(",") ? input.split(",").pop() ?? input : input
    const binary = window.atob(clean)
    const bytes = new Uint8Array(binary.length)
    for (let i = 0; i < binary.length; i += 1) {
      bytes[i] = binary.charCodeAt(i)
    }
    return bytes
  } catch {
    return null
  }
}
