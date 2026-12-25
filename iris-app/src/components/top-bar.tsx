// 顶栏：品牌与状态、当前智能体、常用工具和会话操作菜单；
// 桌面壳里再补上窗口按钮（最小化 / 最大化 / 关闭）并充当可拖动的标题栏。

import { IrisMark } from "@/components/iris-mark"
import {
  ArchiveIcon,
  MoreIcon,
  Grid2X2Icon,
  MonitorIcon,
  MoonIcon,
  RouterIcon,
  SunIcon,
  SlidersHorizontalIcon,
  Trash2Icon,
  WindowCloseIcon,
  WindowMaxIcon,
  WindowMinIcon,
} from "@/components/icons"
import { DropdownMenu, DropdownMenuTrigger, DropdownMenuContent, DropdownMenuItem } from "@/components/ui/dropdown-menu"
import { Button } from "@/components/ui/button"
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip"
import {
  closeWindow,
  drawsMacTrafficLights,
  drawsWindowControls,
  inDesktop,
  minimizeWindow,
  startWindowDrag,
  toggleMaximizeWindow,
  toggleWindowFullscreen,
} from "@/lib/desktop"
import { toggleThemeMode } from "@/lib/theme"
import { cn } from "@/lib/utils"
import { useEffect, useState } from "react"
import type { AppState } from "@/lib/types"

export type TopBarProps = {
  state: AppState | null
  loadFailed?: boolean
  streaming?: boolean
  hasMessages?: boolean
  onOpenTools: () => void
  onOpenSettings: () => void
  onResetSession: () => void
  onArchive: () => void
  /** 智能体与会话选择器（渲染在状态点右侧）。 */
  agentSlot?: React.ReactNode
  /** 对端审批中心（渲染在右侧按钮组里）。 */
  approvalSlot?: React.ReactNode
  browserOpen?: boolean
  onToggleBrowser?: () => void
  onOpenPeers?: () => void
  /** 设备按钮是否提示未读状态（如新候选）。 */
  peersAttention?: boolean
}

type Status = { label: string; dot: string; title?: string }

function statusOf(state: AppState | null, streaming: boolean): Status {
  if (!state) {
    return { label: "连接中", dot: "bg-muted-foreground" }
  }
  if (!state.runtime.running) {
    return {
      label: "服务未启动",
      dot: "bg-destructive",
      title: state.runtime.error,
    }
  }
  if (!state.configured) {
    return { label: "模型未配置", dot: "bg-[#c28b45]" }
  }
  if (streaming) {
    return { label: "执行中", dot: "bg-primary", title: "模型正在处理当前回合" }
  }
  return { label: "就绪", dot: "bg-[#4f9478]", title: "已连接，可发送消息" }
}

type IconActionProps = {
  label: string
  onClick: () => void
  active?: boolean
  children: React.ReactNode
}

function IconAction({ label, onClick, active, children }: IconActionProps) {
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <Button
          aria-label={label}
          aria-pressed={active}
          className={cn(
            "top-icon-btn size-[26px] p-0 text-muted-foreground hover:bg-muted hover:text-foreground",
            active && "top-icon-active"
          )}
          onClick={onClick}
          size="icon-sm"
          type="button"
          variant="ghost"
        >
          {children}
        </Button>
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  )
}

export function TopBar({
  state,
  loadFailed = false,
  streaming = false,
  hasMessages = false,
  onOpenTools,
  onOpenSettings,
  onResetSession,
  onArchive,
  agentSlot,
  approvalSlot,
  browserOpen = false,
  onToggleBrowser,
  onOpenPeers,
  peersAttention = false,
}: TopBarProps) {
  const status: Status = loadFailed ? { label: "连接失败", dot: "bg-destructive" } : statusOf(state, streaming)
  const [dark, setDark] = useState(() =>
    typeof document !== "undefined" && document.documentElement.classList.contains("dark")
  )
  useEffect(() => {
    const root = document.documentElement
    const sync = () => setDark(root.classList.contains("dark"))
    sync()
    const obs = new MutationObserver(sync)
    obs.observe(root, { attributes: true, attributeFilter: ["class"] })
    return () => obs.disconnect()
  }, [])

  const desktop = inDesktop()
  const customControls = drawsWindowControls()
  const macLights = drawsMacTrafficLights()

  const onTitleBarBlank = (target: EventTarget | null) => {
    const el = target as HTMLElement | null
    return !el?.closest("button, input, select, textarea, a, [role='button'], [role='switch']")
  }

  return (
    <header
      className="app-header relative z-20 h-10 shrink-0 select-none border-b bg-sidebar"
      // 桌面壳没有原生标题栏：顶栏非交互空白处按下即拖窗口，双击切换最大化。
      onMouseDown={(event) => {
        if (!desktop || event.button !== 0 || !onTitleBarBlank(event.target)) {
          return
        }
        startWindowDrag()
      }}
      onDoubleClick={(event) => {
        if (!desktop || !onTitleBarBlank(event.target)) return
        toggleMaximizeWindow()
      }}
    >
      <div
        className={cn("flex h-full w-full items-center justify-between gap-2 px-4", desktop && "px-3")}
      >
      <div className="topbar-left flex min-w-0 items-center gap-2">
        {macLights && (
          <div className="mac-traffic-lights group flex shrink-0 items-center gap-2 pr-1" aria-label="窗口控制">
            <button
              aria-label="关闭窗口"
              className="flex size-3 items-center justify-center rounded-full border border-black/15 bg-[#ff5f57] text-[#5b1d18]"
              onClick={closeWindow}
              title="关闭"
              type="button"
            >
              <svg className="size-2 opacity-0 group-hover:opacity-100" viewBox="0 0 8 8"><path d="M1.5 1.5l5 5m0-5l-5 5" stroke="currentColor" strokeWidth="1.3" /></svg>
            </button>
            <button
              aria-label="最小化窗口"
              className="flex size-3 items-center justify-center rounded-full border border-black/15 bg-[#febc2e] text-[#5c3f0b]"
              onClick={minimizeWindow}
              title="最小化"
              type="button"
            >
              <svg className="size-2 opacity-0 group-hover:opacity-100" viewBox="0 0 8 8"><path d="M1.5 4h5" stroke="currentColor" strokeWidth="1.3" /></svg>
            </button>
            <button
              aria-label="切换全屏"
              className="flex size-3 items-center justify-center rounded-full border border-black/15 bg-[#28c840] text-[#0e4918]"
              onClick={toggleWindowFullscreen}
              title="全屏"
              type="button"
            >
              <svg className="size-2 opacity-0 group-hover:opacity-100" viewBox="0 0 8 8"><path d="M2 2h4v4" fill="none" stroke="currentColor" strokeWidth="1.2" /></svg>
            </button>
          </div>
        )}
        <span className="wordmark flex shrink-0 items-center gap-2 text-foreground"><IrisMark className="size-[18px] shrink-0 text-foreground" />智瞳</span>
        <span
          className="topbar-status flex h-6 shrink-0 items-center gap-1.5 text-caption leading-4 text-muted-foreground"
          aria-label={status.label}
          title={status.title ?? status.label}
        >
          <span className={cn("status-light size-1.5 shrink-0 rounded-full", status.dot)} />
          <span className="topbar-status-label hidden leading-4 min-[900px]:inline-flex min-[900px]:items-center">{status.label}</span>
        </span>
        {agentSlot && <span aria-hidden="true" className="topbar-divider mx-1.5 h-3.5 w-px shrink-0 bg-border" />}
        {agentSlot && <span className="topbar-agent-slot flex min-w-0 items-center">{agentSlot}</span>}
      </div>

      <div className="topbar-right flex shrink-0 items-center gap-1.5">
        <div className="topbar-icon-group flex items-center gap-1">
          {approvalSlot}
          {onOpenPeers && (
            <IconAction
              label={peersAttention ? "设备与配对（有新的候选设备）" : "设备与配对"}
              onClick={onOpenPeers}
            >
              <RouterIcon className={cn(peersAttention && "text-amber-500")} />
            </IconAction>
          )}
          {onToggleBrowser && (
            <IconAction
              active={browserOpen}
              label={browserOpen ? "收起浏览器面板" : "打开浏览器面板"}
              onClick={onToggleBrowser}
            >
              <MonitorIcon />
            </IconAction>
          )}
          <IconAction
            label={dark ? "切换到浅色模式" : "切换到深色模式"}
            onClick={() => toggleThemeMode()}
          >
            {dark ? <SunIcon /> : <MoonIcon />}
          </IconAction>
          <IconAction
            label="外观方案与灯膜"
            onClick={() => window.dispatchEvent(new CustomEvent("iris-open-skin-studio"))}
          >
            <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden="true">
              <rect x="1.75" y="1.75" width="5.25" height="5.25" rx="1.2" />
              <rect x="9" y="1.75" width="5.25" height="5.25" rx="2.6" />
              <rect x="1.75" y="9" width="5.25" height="5.25" rx="2.6" />
              <rect x="9" y="9" width="5.25" height="5.25" rx="1.2" />
            </svg>
          </IconAction>
          <IconAction
            label={`工具与策略（当前策略集：${state?.policy.active ?? "未选择"}）`}
            onClick={onOpenTools}
          >
            <Grid2X2Icon />
          </IconAction>
          <IconAction label="模型配置" onClick={onOpenSettings}>
            <SlidersHorizontalIcon />
          </IconAction>
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <Button aria-label="会话操作" size="icon-sm" className="top-icon-btn size-[26px] p-0 text-muted-foreground hover:bg-muted hover:text-foreground" variant="ghost">
                <MoreIcon className="size-[15px]" />
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end" className="w-44 p-1">
              <DropdownMenuItem className="h-7 rounded-sm" disabled={!hasMessages || streaming} onSelect={onArchive}>
                <ArchiveIcon />归档当前话题
              </DropdownMenuItem>
              <DropdownMenuItem className="h-7 rounded-sm" variant="destructive" onSelect={onResetSession}>
                <Trash2Icon />清空会话
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        </div>

        {customControls && (
          <div className="topbar-window-controls ml-1 flex items-center gap-0.5 border-l border-border/60 pl-1.5">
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
      </div>
    </header>
  )
}

/** 桌面壳的窗口按钮：比图标操作更紧凑，关闭按钮悬停变红。 */
function WindowButton({
  label,
  onClick,
  danger,
  children,
}: {
  label: string
  onClick: () => void
  danger?: boolean
  children: React.ReactNode
}) {
  return (
    <Button
      aria-label={label}
      className={cn(
        "top-window-btn size-6 p-0 text-muted-foreground hover:bg-muted hover:text-foreground",
        danger && "hover:border-transparent hover:bg-destructive/10 hover:text-destructive"
      )}
      onClick={onClick}
      size="icon-sm"
      title={label}
      type="button"
      variant="ghost"
    >
      {children}
    </Button>
  )
}
