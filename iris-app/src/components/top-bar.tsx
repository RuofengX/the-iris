// 顶栏：品牌与状态点、当前模型，右上角一排按钮——工具与策略 / 设置 / 归档 / 清空；
// 桌面壳里再补上窗口按钮（最小化 / 最大化 / 关闭）并充当可拖动的标题栏。

import {
  ArchiveIcon,
  BlocksIcon,
  MinusIcon,
  SlidersHorizontalIcon,
  SquareIcon,
  Trash2Icon,
  XIcon,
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
import { countOpen } from "@/lib/policy"
import { cn } from "@/lib/utils"
import type { AppState } from "@/lib/types"

export type TopBarProps = {
  state: AppState | null
  onOpenTools: () => void
  onOpenSettings: () => void
  onResetSession: () => void
  onArchive: () => void
}

type Status = { label: string; dot: string; title?: string }

function statusOf(state: AppState | null): Status {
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
  return { label: "运行中", dot: "bg-emerald-500" }
}

type IconActionProps = {
  label: string
  onClick: () => void
  danger?: boolean
  children: React.ReactNode
}

function IconAction({ label, onClick, danger, children }: IconActionProps) {
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <Button
          aria-label={label}
          className={cn(
            "size-8 text-muted-foreground hover:text-foreground",
            danger && "hover:text-destructive"
          )}
          onClick={onClick}
          size="icon"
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
  onOpenTools,
  onOpenSettings,
  onResetSession,
  onArchive,
}: TopBarProps) {
  const status = statusOf(state)
  const totalTools = state ? state.tools.length : 0
  const liveTools = state ? countOpen(state, state.tools) : 0

  const desktop = inDesktop()
  const customControls = drawsWindowControls()
  // macOS 的系统红绿灯叠在顶栏左侧，要留出位置。
  const macLeftPadding = desktop && isMac()

  return (
    <header
      className={cn(
        "flex h-14 shrink-0 items-center justify-between gap-3 border-b pr-1 select-none",
        macLeftPadding ? "pl-[76px]" : "pl-4"
      )}
      // 桌面壳没有原生标题栏：顶栏空白处按下即拖窗口。
      onMouseDown={(event) => {
        if (desktop && event.button === 0 && event.target === event.currentTarget) {
          startWindowDrag()
        }
      }}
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
          <span className={cn("size-2 rounded-full", status.dot)} />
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
            label={`工具与策略（${liveTools}/${totalTools} 个不是「关」· 策略集 ${state?.policy.active ?? "未选"}）`}
            onClick={onOpenTools}
          >
            <BlocksIcon />
          </IconAction>
          <IconAction label="模型配置" onClick={onOpenSettings}>
            <SlidersHorizontalIcon />
          </IconAction>
          <IconAction label="归档当前话题" onClick={onArchive}>
            <ArchiveIcon />
          </IconAction>
          <IconAction label="清空会话" onClick={onResetSession} danger>
            <Trash2Icon />
          </IconAction>
        </div>

        {customControls && (
          <div className="ml-1 flex items-center">
            <WindowButton label="最小化" onClick={minimizeWindow}>
              <MinusIcon className="size-4" />
            </WindowButton>
            <WindowButton label="最大化" onClick={toggleMaximizeWindow}>
              <SquareIcon className="size-3.5" />
            </WindowButton>
            <WindowButton danger label="关闭" onClick={closeWindow}>
              <XIcon className="size-4" />
            </WindowButton>
          </div>
        )}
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
        "flex h-8 w-10 cursor-pointer items-center justify-center text-muted-foreground transition-colors hover:bg-accent hover:text-foreground",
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
