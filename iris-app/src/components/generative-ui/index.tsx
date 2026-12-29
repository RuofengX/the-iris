import { createContext, useContext, useEffect, useMemo, useRef, useState } from "react"
import type { ReactNode } from "react"
import {
  buildCardSrcDoc,
  decideGenerativeRender,
  isThemeAttributeName,
  parseCardIncomingMessage,
  type UiCardDoc,
} from "@/lib/generative-ui"
import { WorkspaceWindowContext } from "@/lib/a2ui/context"

/** 生成式卡片内的交互回传：只放行显式动作，回传文本会作为用户可见消息发出。 */
export type GenerativeAction =
  | { type: "send_message"; text: string }
  | { type: "switch_agent"; agent_ref: string }

const GenerativeUIContext = createContext<{
  onAction?: (action: GenerativeAction) => void
}>({})

export function GenerativeUIProvider({
  children,
  onAction,
}: {
  children: ReactNode
  onAction?: (action: GenerativeAction) => void
}) {
  return (
    <GenerativeUIContext.Provider value={{ onAction }}>
      {children}
    </GenerativeUIContext.Provider>
  )
}

const THEME_VARS = [
  "--background",
  "--foreground",
  "--card",
  "--card-foreground",
  "--popover",
  "--popover-foreground",
  "--muted",
  "--muted-foreground",
  "--border",
  "--input",
  "--primary",
  "--primary-foreground",
  "--accent",
  "--accent-foreground",
  "--glow-a",
  "--highlight",
  "--glow",
  "--radius",
  "--control-radius",
]

/** 读取宿主当前主题的真实 CSS 变量值，注入 iframe 保证卡片与 Iris 原生配色一致。 */
function readHostThemeVars(): { vars: Record<string, string>; scheme: "light" | "dark" } {
  const scheme = document.documentElement.classList.contains("dark") ? "dark" : "light"
  const computed = getComputedStyle(document.documentElement)
  const vars: Record<string, string> = {}
  for (const key of THEME_VARS) {
    const val = computed.getPropertyValue(key).trim()
    if (val) vars[key] = val
  }
  return { vars, scheme }
}

function AiGeneratedCard({ doc }: { doc: UiCardDoc }) {
  const { onAction } = useContext(GenerativeUIContext)
  const windowContext = useContext(WorkspaceWindowContext)
  const iframeRef = useRef<HTMLIFrameElement | null>(null)
  const [height, setHeight] = useState(120)
  const [themeTick, setThemeTick] = useState(0)

  // 同时观察 <html> 的 class 与 data-*（如 Lumon 只改 data-* 属性），微任务防抖合并连续属性变更。
  // 回调只读变量并向 iframe postMessage，不回写 <html> 属性，不会形成自触发循环。
  useEffect(() => {
    let scheduled = false
    let disposed = false
    const observer = new MutationObserver((records) => {
      const relevant = records.some(
        (record) => record.type === "attributes" && isThemeAttributeName(record.attributeName)
      )
      if (!relevant || scheduled) return
      scheduled = true
      queueMicrotask(() => {
        scheduled = false
        if (!disposed) setThemeTick((t) => t + 1)
      })
    })
    observer.observe(document.documentElement, { attributes: true })
    return () => {
      disposed = true
      observer.disconnect()
    }
  }, [])

  useEffect(() => {
    const target = iframeRef.current?.contentWindow
    if (!target) return
    const { vars, scheme } = readHostThemeVars()
    target.postMessage(
      { type: "iris:ui-theme", vars: { ...vars, "--card-scheme": scheme } },
      "*"
    )
  }, [themeTick])

  useEffect(() => {
    const onMessage = (event: MessageEvent) => {
      // 严格只接受当前卡片 iframe 自身窗口发来的消息。
      if (!iframeRef.current || event.source !== iframeRef.current.contentWindow) return
      const incoming = parseCardIncomingMessage(event.data)
      if (!incoming) return
      if (incoming.kind === "height") {
        const next = Math.min(720, Math.max(44, Math.ceil(incoming.height) + 2))
        setHeight((prev) => (Math.abs(prev - next) > 1 ? next : prev))
      } else if (incoming.kind === "send_message") {
        if (onAction) {
          onAction({ type: "send_message", text: incoming.text })
        } else if (windowContext) {
          // 无外层 onAction 时（如内嵌会话视图），退回当前窗口可见会话而非全局会话。
          const pending = windowContext.sendVisibleMessage(incoming.text)
          if (pending && typeof pending.then === "function") void pending.catch(() => {})
        }
      } else if (incoming.kind === "switch_agent") {
        // 映射到 App.tsx 已处理的既有动作 type：App.tsx 校验本地非 peer 会话存在则切换，否则按 agent_ref 新建。
        onAction?.({ type: "switch_agent", agent_ref: incoming.agent_ref })
      }
    }
    window.addEventListener("message", onMessage)
    return () => window.removeEventListener("message", onMessage)
  }, [onAction, windowContext])

  const srcDoc = useMemo(() => {
    const { vars, scheme } = readHostThemeVars()
    return buildCardSrcDoc(doc, vars, scheme)
  }, [doc.html, doc.title])

  return (
    <div className="my-1 w-full overflow-hidden rounded-[var(--radius)]" data-generative-ui="ai-card">
      <iframe
        ref={iframeRef}
        title={doc.title || "AI 生成卡片"}
        sandbox="allow-scripts"
        referrerPolicy="no-referrer"
        srcDoc={srcDoc}
        className="block w-full border-0 bg-transparent"
        style={{ height }}
      />
    </div>
  )
}

function GenerativeLoading() {
  return (
    <div
      className="py-2"
      data-generative-ui="ai-card-loading"
    >
      <div className="flex items-center gap-2 text-xs text-muted-foreground">
        <span className="size-1.5 animate-pulse rounded-full bg-primary/60" />
        正在生成卡片…
      </div>
      <div className="mt-2.5 space-y-2">
        <div className="h-3.5 w-2/3 animate-pulse rounded bg-muted/70" />
        <div className="h-8 w-full animate-pulse rounded bg-muted/50" />
      </div>
    </div>
  )
}

/**
 * 生成式 UI 挂载点：render_ui 工具渲染 AI 自写卡片，其余一律渲染 fallback（原工具卡/审批卡）。
 */
export function GenerativeOrFallback({
  part,
  fallback,
}: {
  part: { type: string; name?: string; state: string; input?: unknown; output?: unknown }
  fallback: ReactNode
}) {
  const decision = decideGenerativeRender(part)
  if (decision.mode === "loading") return <GenerativeLoading />
  if (decision.mode === "card") return <AiGeneratedCard doc={decision.doc} />
  return <>{fallback}</>
}
