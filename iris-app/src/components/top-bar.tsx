// 顶栏：品牌与状态点、当前模型，右上角一排按钮——工具与策略 / 设置 / 归档 / 清空；
// 桌面壳里再补上窗口按钮（最小化 / 最大化 / 关闭）并充当可拖动的标题栏。

import {
  ArchiveIcon,
  Grid2X2Icon,
  MoonIcon,
  SunIcon,
  SlidersHorizontalIcon,
  Trash2Icon,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip"
import {
  closeWindow,
  drawsWindowControls,
  inDesktop,
  isMac,
  minimizeWindow,
  startWindowDrag,
  toggleMaximizeWindow,
} from "@/lib/desktop"
import { toggleThemeMode } from "@/lib/theme"
import { cn } from "@/lib/utils"
import { useEffect, useState } from "react"
import type { AppState } from "@/lib/types"

export type TopBarProps = {
  state: AppState | null
  streaming?: boolean
  hasMessages?: boolean
  onOpenTools: () => void
  onOpenSettings: () => void
  onResetSession: () => void
  onArchive: () => void
}

type Status = { label: string; dot: string; title?: string }

function statusOf(state: AppState | null, streaming: boolean): Status {
  if (!state) {
    return { label: "连接中", dot: "bg-muted-foreground" }
  }
  if (!state.runtime.running) {
    return {
      label: "后端未运行",
      dot: "bg-destructive",
      title: state.runtime.error,
    }
  }
  if (!state.configured) {
    return { label: "模型未配置", dot: "bg-amber-500" }
  }
  if (streaming) {
    return { label: "执行中", dot: "bg-[var(--glow-a,#6ec6ff)]", title: "模型正在处理当前回合" }
  }
  return { label: "就绪", dot: "bg-emerald-500", title: "已连接，可发送消息" }
}

type IconActionProps = {
  label: string
  onClick: () => void
  danger?: boolean
  disabled?: boolean
  children: React.ReactNode
}

function IconAction({ label, onClick, danger, disabled, children }: IconActionProps) {
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <Button
          aria-label={label}
          disabled={disabled}
          className={cn(
            "top-icon-btn size-[26px] border border-transparent p-0 text-muted-foreground hover:border-border hover:bg-muted/60 hover:text-foreground",
            danger && "hover:text-destructive"
          )}
          onClick={onClick}
          size="icon-xs"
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
}: TopBarProps) {
  const status = statusOf(state, streaming)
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
  // macOS 的系统红绿灯叠在顶栏左侧，要留出位置。
  const macLeftPadding = desktop && isMac()

  return (
    <header
      className="relative z-20 h-11 shrink-0 border-b bg-background select-none"
      // 桌面壳没有原生标题栏：顶栏空白处按下即拖窗口。
      onMouseDown={(event) => {
        if (desktop && event.button === 0 && event.target === event.currentTarget) {
          startWindowDrag()
        }
      }}
    >
      <div
        className={cn("app-column-inner flex h-full items-center justify-between gap-3", macLeftPadding && "!pl-[76px]")}
        
      >
      <div
        className="flex min-w-0 items-center gap-2.5"
        onMouseDown={(event) => {
          if (desktop && event.button === 0) {
            startWindowDrag()
          }
        }}
      >
        <span className="font-semibold text-sm tracking-tight">Iris</span>
        <span
          className="flex items-center gap-1.5 text-muted-foreground text-xs"
          title={status.title}
        >
          <span className={cn("size-[7px] shrink-0", status.dot)} />
          {status.label}
        </span>
      </div>

      <div className="flex min-w-0 items-center gap-2">
        {state?.model && (
          <span
            className="hidden max-w-44 truncate text-muted-foreground text-xs sm:inline"
            title={state.model}
          >
            {state.model}
          </span>
        )}

        <div className="flex items-center gap-1">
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
          <IconAction label="模型配置" onClick={onOpenSettings}>
            <SlidersHorizontalIcon />
          </IconAction>
          <IconAction
            label={streaming ? "正在执行中，回合结束后才能归档" : hasMessages ? "归档当前话题" : "当前会话为空，暂无可归档内容"}
            onClick={onArchive}
            disabled={!hasMessages || streaming}
          >
            <ArchiveIcon />
          </IconAction>
          <IconAction label="清空会话" onClick={onResetSession} danger>
            <Trash2Icon />
          </IconAction>
        </div>

        {customControls && (
          <div className="ml-1 flex items-center gap-1 border-l border-border/70 pl-2">
            <WindowButton label="最小化" onClick={minimizeWindow}>
              <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.3"><path d="M2 6h8" /></svg>
            </WindowButton>
            <WindowButton label="最大化" onClick={toggleMaximizeWindow}>
              <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.2"><rect x="2.5" y="2.5" width="7" height="7" /></svg>
            </WindowButton>
            <WindowButton danger label="关闭" onClick={closeWindow}>
              <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.3"><path d="m3 3 6 6M9 3 3 9" /></svg>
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
    <button
      aria-label={label}
      className={cn(
        "flex size-[26px] cursor-pointer items-center justify-center rounded-[4px] border border-transparent text-muted-foreground transition-colors hover:border-border hover:bg-muted/60 hover:text-foreground",
        danger && "hover:bg-destructive hover:text-destructive-foreground"
      )}
      onClick={onClick}
      title={label}
      type="button"
    >
      {children}
    </button>
  )
}
