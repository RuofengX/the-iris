// 副窗口根：自绘无边框顶栏 + 统一底层会话视图 + 本窗口专属内嵌浏览器面板。
// 不挂侧边栏；日夜模式通过同源 localStorage 存储事件自动跟随主窗口。

import { useEffect, useState } from "react"
import { AgentAvatar } from "@/components/agent-avatar"
import { BrowserPanel } from "@/components/browser-panel"
import { ContextSessionView } from "@/components/context-session-view"
import { IrisMark } from "@/components/iris-mark"
import { describeAgent } from "@/components/sidebar"
import { MacTrafficLights, WindowButton } from "@/components/top-bar"
import { MonitorIcon, WindowCloseIcon, WindowMaxIcon, WindowMinIcon } from "@/components/icons"
import { Button } from "@/components/ui/button"
import { focusWindow, getAgents } from "@/lib/api"
import {
  closeWindow,
  drawsMacTrafficLights,
  drawsWindowControls,
  inDesktop,
  minimizeWindow,
  startWindowDrag,
  toggleMaximizeWindow,
} from "@/lib/desktop"
import { shortContextId } from "@/lib/window-url"
import type { AgentInfo } from "@/lib/types"
import { cn } from "@/lib/utils"
import type { WindowTarget } from "@/lib/window-url"

export function ConversationWindow({ target }: { target: WindowTarget }) {
  const [agents, setAgents] = useState<AgentInfo[]>([])
  const [browserOpen, setBrowserOpen] = useState(false)
  const [preferredBrowserInstance, setPreferredBrowserInstance] = useState<string | null>(null)
  const [toast, setToast] = useState<string | null>(null)
  const session = target.session

  useEffect(() => {
    let disposed = false
    void getAgents()
      .then((list) => {
        if (!disposed && list) setAgents(list)
      })
      .catch(() => {})
    return () => {
      disposed = true
    }
  }, [])

  useEffect(() => {
    if (!toast) return
    const timer = window.setTimeout(() => setToast(null), 3000)
    return () => window.clearTimeout(timer)
  }, [toast])

  const desktop = inDesktop()
  const customControls = drawsWindowControls()
  const macLights = drawsMacTrafficLights()

  if (!session) {
    return (
      <div className="iris-shell flex h-dvh w-full flex-col items-center justify-center gap-2 text-muted-foreground">
        <span>窗口参数不完整，无法打开会话。</span>
        <Button onClick={() => closeWindow()} size="sm" type="button" variant="outline">
          关闭窗口
        </Button>
      </div>
    )
  }

  const info = describeAgent(agents, session.agent_ref)
  const title = `${info.name} · ${shortContextId(session.context_id)}`
  const ownerKey = `${session.agent_ref}!${session.context_id}`

  const onTitleBarBlank = (target: EventTarget | null) => {
    const el = target as HTMLElement | null
    return !el?.closest("button, input, select, textarea, a, [role='button'], [role='switch'], [data-no-drag]")
  }

  return (
    <div className="iris-shell relative flex h-dvh w-full flex-col overflow-hidden text-foreground">
      <header
        className="app-header context-window-header relative z-20 flex h-8 shrink-0 select-none items-center gap-2 border-b bg-sidebar px-3"
        onMouseDown={(event) => {
          if (!desktop || event.button !== 0 || event.detail > 1 || !onTitleBarBlank(event.target)) return
          startWindowDrag()
        }}
        onDoubleClick={(event) => {
          if (!desktop || !onTitleBarBlank(event.target)) return
          toggleMaximizeWindow()
        }}
      >
        {macLights && <MacTrafficLights />}
        <div className="flex h-7 min-w-0 flex-1 items-center gap-2">
          <IrisMark className="size-4 shrink-0 text-foreground" />
          <AgentAvatar icon={info.agent?.icon} size="xs" />
          <span className="min-w-0 truncate text-xs font-medium leading-4 text-foreground" title={title}>{title}</span>
        </div>
        <div className="flex shrink-0 items-center gap-1.5">
          <Button
            aria-label={browserOpen ? "收起本窗口浏览器" : "打开本窗口浏览器"}
            aria-pressed={browserOpen}
            className={cn(
              "top-icon-btn size-[26px] shrink-0 rounded-[5px] p-0 text-muted-foreground hover:text-foreground",
              browserOpen && "top-icon-active"
            )}
            onClick={() => setBrowserOpen((v) => !v)}
            size="icon-sm"
            title={browserOpen ? "收起本窗口浏览器" : "打开本窗口专属浏览器"}
            type="button"
            variant="ghost"
          >
            <MonitorIcon className="size-[15px]" />
          </Button>
          {customControls && (
            <div className="topbar-window-controls ml-1 flex shrink-0 items-center gap-0.5 border-l border-border/60 pl-2">
              <WindowButton label="最小化" onClick={minimizeWindow}>
                <WindowMinIcon className="size-3" />
              </WindowButton>
              <WindowButton label="最大化" onClick={toggleMaximizeWindow}>
                <WindowMaxIcon className="size-3" />
              </WindowButton>
              <WindowButton danger label="关闭" onClick={closeWindow}>
                <WindowCloseIcon className="size-3" />
              </WindowButton>
            </div>
          )}
        </div>
      </header>
      {toast && (
        <div className="absolute top-12 left-1/2 z-50 -translate-x-1/2 rounded-md border bg-popover px-3 py-1.5 text-xs shadow-md">
          {toast}
        </div>
      )}
      {/* .workspace 提供容器查询上下文（cqi 与 @container），.chat-column 让输入框 cqi 对齐真实对话列宽 */}
      <div className="workspace relative z-10 flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden">
        <div className="split flex min-h-0 flex-1 overflow-hidden">
          <div className="chat-column relative flex min-h-0 min-w-0 flex-1 flex-col">
            <ContextSessionView
              agentRef={session.agent_ref}
              contextId={session.context_id}
              mode="window"
              onOpenInMainWindow={() => {
                void focusWindow("main", {
                  agent_ref: session.agent_ref,
                  context_id: session.context_id,
                }).catch(() => {
                  // 主窗口不可用时仍保留副窗口继续对话。
                })
              }}
              titleHint={info.name}
              onBrowserAutoOpen={(instanceId) => {
                if (instanceId) setPreferredBrowserInstance(instanceId)
                setBrowserOpen(true)
              }}
            />
          </div>
          {browserOpen && (
            <div className="browser-pane relative shrink-0">
              <BrowserPanel
                conversationId={session.context_id}
                ownerKey={ownerKey}
                preferredInstanceId={preferredBrowserInstance}
                onClose={() => setBrowserOpen(false)}
                onToast={setToast}
              />
            </div>
          )}
        </div>
      </div>
    </div>
  )
}
