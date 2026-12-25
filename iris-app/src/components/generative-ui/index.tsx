import { createContext, useContext, useEffect, useMemo, useRef, useState } from "react"
import type { ReactNode } from "react"
import {
  buildCardSrcDoc,
  decideGenerativeRender,
  type UiCardDoc,
} from "@/lib/generative-ui"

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
  const iframeRef = useRef<HTMLIFrameElement | null>(null)
  const [height, setHeight] = useState(120)
  const [themeTick, setThemeTick] = useState(0)

  // 主题切换时只通过 postMessage 更新 iframe 内 CSS 变量，不重载 iframe（保留卡片内交互状态）。
  useEffect(() => {
    const observer = new MutationObserver(() => setThemeTick((t) => t + 1))
    observer.observe(document.documentElement, { attributes: true, attributeFilter: ["class"] })
    return () => observer.disconnect()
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
      const data = event.data as { type?: unknown; height?: unknown; text?: unknown } | null
      if (!data || typeof data !== "object") return
      if (data.type === "iris:ui-height" && typeof data.height === "number" && Number.isFinite(data.height)) {
        const next = Math.min(720, Math.max(44, Math.ceil(data.height) + 2))
        setHeight((prev) => (Math.abs(prev - next) > 1 ? next : prev))
      } else if (data.type === "iris:ui-send" && typeof data.text === "string") {
        const text = data.text.trim()
        if (text) onAction?.({ type: "send_message", text })
      }
    }
    window.addEventListener("message", onMessage)
    return () => window.removeEventListener("message", onMessage)
  }, [onAction])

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
