// 顶栏：极简左侧导航（仅侧栏开关，不设品牌 Logo / 状态灯 / 身份标签，留白作窗口拖拽区）、右侧常用工具与窗口控制；
// 桌面壳里再补上窗口按钮（最小化 / 最大化 / 关闭）并充当可拖动的标题栏。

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
import { useUiMode } from "@/lib/a2ui/ui-mode-store"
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
  /** 侧边栏开合按钮：放在品牌区最左侧的导航位，与右侧「当前智能体」身份簇分开，
      避免把导航控件混在身份徽标旁边造成阅读顺序错位。 */
  leadingSlot?: React.ReactNode
  /** 智能体与会话选择器（渲染在状态点右侧）。 */
  agentSlot?: React.ReactNode
  /** 对端审批中心（渲染在右侧按钮组里）。 */
  approvalSlot?: React.ReactNode
  browserOpen?: boolean
  onToggleBrowser?: () => void
  onOpenPeers?: () => void
  /** 设备按钮是否提示未读状态（如新候选）。 */
  peersAttention?: boolean
  /** A2UI 工作区正在更新（模型已调 ui_update 但界面尚未对齐/重拉），在标题栏中央展示胶囊。 */
  uiUpdating?: boolean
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
            "top-icon-btn size-[22px] p-0 text-muted-foreground hover:bg-muted hover:text-foreground",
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
  streaming = false,
  hasMessages = false,
  onOpenTools,
  onOpenSettings,
  onResetSession,
  onArchive,
  leadingSlot,
  approvalSlot,
  browserOpen = false,
  onToggleBrowser,
  onOpenPeers,
  peersAttention = false,
  uiUpdating = false,
}: TopBarProps) {
  const [dark, setDark] = useState(() =>
    typeof document !== "undefined" && document.documentElement.classList.contains("dark")
  )
  // 标题栏保持原有按钮不增改，仅在 A2UI 模式下居中显示「界面更新中」状态胶囊。
  const { mode: uiMode } = useUiMode()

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

  // 纯展示区域（如当前智能体身份簇）不在排除列表里：鼠标按下可正常拖动窗口；
  // 交互控件（按钮、输入框、链接、菜单触发器等）才排除，避免误拖或误点。
  const onTitleBarBlank = (target: EventTarget | null) => {
    const el = target as HTMLElement | null
    return !el?.closest("button, input, select, textarea, a, [role='button'], [role='switch'], [data-no-drag]")
  }

  return (
    <header
      className="app-header relative z-20 h-8 shrink-0 select-none border-b bg-sidebar"
      // 桌面壳没有原生标题栏：顶栏非交互空白处按下即拖窗口，双击切换最大化。
      onMouseDown={(event) => {
        // 双击的第二次按下不重复触发拖拽，交给双击最大化/还原处理。
        if (!desktop || event.button !== 0 || event.detail > 1 || !onTitleBarBlank(event.target)) {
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
        className={cn("topbar-inner relative flex h-full w-full items-center justify-between gap-2 px-4", desktop && "px-3")}
      >
      <div className="topbar-left flex min-w-0 items-center">
        {macLights && <MacTrafficLights />}
        {leadingSlot && <span className="topbar-leading flex shrink-0 items-center">{leadingSlot}</span>}
      </div>

      {uiMode === "a2ui_responsive" && uiUpdating && (
        <div
          aria-live="polite"
          className="pointer-events-none absolute left-1/2 top-1/2 flex -translate-x-1/2 -translate-y-1/2 items-center gap-1.5 rounded-full border border-border/70 bg-background/95 px-2.5 py-0.5 text-[11px] font-medium leading-4 text-foreground shadow-sm"
          data-ui-updating-pill="true"
          role="status"
        >
          <svg aria-hidden="true" className="size-3 animate-spin text-primary" fill="none" viewBox="0 0 16 16">
            <circle cx="8" cy="8" r="6" stroke="currentColor" strokeOpacity="0.25" strokeWidth="2" />
            <path d="M14 8a6 6 0 0 0-6-6" stroke="currentColor" strokeLinecap="round" strokeWidth="2" />
          </svg>
          <span>界面更新中</span>
        </div>
      )}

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
            label={`工具与策略（当前策略集：${state?.policy.active ?? "未选择"}）`}
            onClick={onOpenTools}
          >
            <Grid2X2Icon />
          </IconAction>
          <IconAction label="设置" onClick={onOpenSettings}>
            <SlidersHorizontalIcon />
          </IconAction>
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <Button aria-label="会话操作" size="icon-sm" className="top-icon-btn size-[22px] p-0 text-muted-foreground hover:bg-muted hover:text-foreground" variant="ghost">
                <MoreIcon className="size-3.5" />
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end" className="w-44 p-1">
              <DropdownMenuItem className="h-6 rounded-[3px]" disabled={!hasMessages || streaming} onSelect={onArchive}>
                <ArchiveIcon />归档当前话题
              </DropdownMenuItem>
              <DropdownMenuItem className="h-6 rounded-[3px]" variant="destructive" onSelect={onResetSession}>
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

/** macOS 红黄绿窗口灯（主窗口与副窗口共用同一套尺寸与间距）。 */
export function MacTrafficLights() {
  return (
    <div className="mac-traffic-lights group flex shrink-0 items-center gap-2 pr-2" aria-label="窗口控制">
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
  )
}

/** 桌面壳的窗口按钮：24px 比 26px 图标操作略小半号，关闭按钮悬停变红（主窗口与副窗口共用）。 */
export function WindowButton({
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
        danger && "top-window-btn-danger hover:border-transparent hover:bg-destructive/10 hover:text-destructive"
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
