// 顶栏：品牌与状态点、当前模型，右上角一排按钮——工具 / 策略 / 设置 / 归档 / 清空。

import {
  ArchiveIcon,
  BlocksIcon,
  BrainIcon,
  ShieldCheckIcon,
  SlidersHorizontalIcon,
  Trash2Icon,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip"
import { cn } from "@/lib/utils"
import type { AppState } from "@/lib/types"

export type TopBarProps = {
  state: AppState | null
  onOpenTools: () => void
  onOpenPolicy: () => void
  onOpenSettings: () => void
  onToggleReasoning: () => void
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
  active?: boolean
  children: React.ReactNode
}

function IconAction({ label, onClick, danger, active, children }: IconActionProps) {
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <Button
          aria-label={label}
          className={cn(
            "size-8 text-muted-foreground hover:text-foreground",
            danger && "hover:text-destructive",
            active && "bg-accent text-foreground"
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
  onOpenPolicy,
  onOpenSettings,
  onToggleReasoning,
  onResetSession,
  onArchive,
}: TopBarProps) {
  const status = statusOf(state)
  const enabledTools = state
    ? Object.values(state.tools).filter(Boolean).length
    : 0
  const totalTools = state ? Object.keys(state.tools).length : 0
  const reasoningOn = state?.prefs.show_reasoning ?? true

  return (
    <header className="flex h-14 shrink-0 items-center justify-between gap-3 border-b px-4">
      <div className="flex min-w-0 items-center gap-2.5">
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
            label={`工具（${enabledTools}/${totalTools} 已启用）`}
            onClick={onOpenTools}
          >
            <BlocksIcon />
          </IconAction>
          <IconAction
            label={`策略：${state?.policy.active ?? "未选"}`}
            onClick={onOpenPolicy}
          >
            <ShieldCheckIcon />
          </IconAction>
          <IconAction
            label={reasoningOn ? "隐藏思考过程" : "显示思考过程"}
            active={reasoningOn}
            onClick={onToggleReasoning}
          >
            <BrainIcon />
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
      </div>
    </header>
  )
}
