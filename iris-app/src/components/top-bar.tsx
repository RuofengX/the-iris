// 顶栏：品牌与状态点、当前模型、策略集下拉、设置 / 清空会话 / 归档。

import {
  ArchiveIcon,
  ChevronDownIcon,
  SettingsIcon,
  Trash2Icon,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu"
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip"
import { cn } from "@/lib/utils"
import type { AppState } from "@/lib/types"

export type TopBarProps = {
  state: AppState | null
  onOpenSettings: () => void
  onResetSession: () => void
  onArchive: () => void
  onPolicyChange: (name: string) => void
  onSavePolicy: () => void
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
  onOpenSettings,
  onResetSession,
  onArchive,
  onPolicyChange,
  onSavePolicy,
}: TopBarProps) {
  const status = statusOf(state)
  const sets = state ? Object.keys(state.policy.sets) : []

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

        {state ? (
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <Button className="gap-1" size="sm" type="button" variant="outline">
                <span className="max-w-40 truncate">
                  策略：{state.policy.active || "未选"}
                </span>
                <ChevronDownIcon className="size-3.5 opacity-60" />
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end">
              <DropdownMenuLabel>策略集</DropdownMenuLabel>
              <DropdownMenuRadioGroup
                onValueChange={onPolicyChange}
                value={state.policy.active}
              >
                {sets.map((name) => (
                  <DropdownMenuRadioItem key={name} value={name}>
                    {name}
                  </DropdownMenuRadioItem>
                ))}
              </DropdownMenuRadioGroup>
              <DropdownMenuSeparator />
              <DropdownMenuItem onSelect={onSavePolicy}>
                另存为新的策略集…
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        ) : null}

        <IconAction label="模型配置" onClick={onOpenSettings}>
          <SettingsIcon />
        </IconAction>
        <IconAction label="清空会话" onClick={onResetSession} danger>
          <Trash2Icon />
        </IconAction>
        <IconAction label="归档当前话题" onClick={onArchive}>
          <ArchiveIcon />
        </IconAction>
      </div>
    </header>
  )
}
