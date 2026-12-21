// 工具开关便当盒：按组分格，每格是工具小方块（开 = 实心，关 = 空心）。
// 整个卡片是一个可折叠紧凑条：叠起时只显示汇总，展开后是 bento 网格。

import { useState } from "react"
import { BlocksIcon, ChevronDownIcon, ShieldIcon } from "lucide-react"
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from "@/components/ui/collapsible"
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip"
import { cn } from "@/lib/utils"
import type { AppState, PolicyValue } from "@/lib/types"

const GROUP_LABELS: Record<string, string> = {
  local: "本机",
  sandbox: "沙箱",
  memory: "记忆",
  skill: "技能",
  graph: "图谱",
  settings: "设置",
}

const GROUP_ORDER = [
  "local",
  "sandbox",
  "memory",
  "skill",
  "graph",
  "settings",
]

export type ToolBentoProps = {
  state: AppState
  onChange: (tools: Record<string, boolean>) => void
}

function policyOf(state: AppState, tool: string): PolicyValue {
  const set = state.policy.sets[state.policy.active]
  return set?.[tool] ?? set?.["*"] ?? "allow"
}

function orderedGroups(state: AppState): [string, string[]][] {
  const entries = Object.entries(state.groups)
  const known = GROUP_ORDER.filter((name) =>
    entries.some(([group]) => group === name)
  ).map((name) => [name, state.groups[name]] as [string, string[]])
  const rest = entries.filter(([group]) => !GROUP_ORDER.includes(group))
  return [...known, ...rest]
}

export function ToolBento({ state, onChange }: ToolBentoProps) {
  const [open, setOpen] = useState(false)
  const groups = orderedGroups(state)
  const allTools = groups.flatMap(([, tools]) => tools)
  const enabledCount = allTools.filter((name) => state.tools[name]).length

  function setGroup(groupTools: string[], value: boolean) {
    const next = { ...state.tools }
    for (const name of groupTools) {
      next[name] = value
    }
    onChange(next)
  }

  function toggleTool(name: string) {
    onChange({ ...state.tools, [name]: !state.tools[name] })
  }

  return (
    <Collapsible
      className="rounded-lg border bg-card/50"
      onOpenChange={setOpen}
      open={open}
    >
      <CollapsibleTrigger asChild>
        <button
          className="flex h-8 w-full cursor-pointer items-center gap-2 px-3 text-muted-foreground text-xs transition-colors hover:text-foreground"
          type="button"
        >
          <BlocksIcon className="size-3.5" />
          <span>工具</span>
          <span className="text-muted-foreground/70">
            {enabledCount} / {allTools.length} 已启用
          </span>
          <ChevronDownIcon
            className={cn(
              "ml-auto size-3.5 transition-transform",
              open && "rotate-180"
            )}
          />
        </button>
      </CollapsibleTrigger>

      <CollapsibleContent>
        <div className="grid grid-cols-2 gap-2 border-t p-2 sm:grid-cols-3">
          {groups.map(([group, groupTools]) => {
            const enabled = groupTools.filter((name) => state.tools[name])
            const allOn = enabled.length === groupTools.length
            const label = GROUP_LABELS[group] ?? group
            return (
              <div
                className="flex flex-col gap-2 rounded-md border bg-background/60 p-2"
                key={group}
              >
                <div className="flex items-center justify-between gap-2">
                  <span className="font-medium text-xs">{label}</span>
                  <button
                    className="cursor-pointer rounded px-1.5 py-0.5 text-[11px] text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
                    onClick={() => setGroup(groupTools, !allOn)}
                    type="button"
                  >
                    {allOn ? "全关" : "全开"}
                  </button>
                </div>
                <div className="flex flex-wrap gap-1.5">
                  {groupTools.map((name) => {
                    const on = Boolean(state.tools[name])
                    const policy = policyOf(state, name)
                    return (
                      <Tooltip key={name}>
                        <TooltipTrigger asChild>
                          <button
                            aria-label={`${name}（${policy}）`}
                            aria-pressed={on}
                            className={cn(
                              "flex size-4 cursor-pointer items-center justify-center rounded-[4px] transition-colors",
                              on
                                ? "bg-primary text-primary-foreground"
                                : "border border-muted-foreground/40 bg-transparent text-muted-foreground"
                            )}
                            onClick={() => toggleTool(name)}
                            type="button"
                          >
                            {policy === "ask" && (
                              <ShieldIcon className="size-2.5" />
                            )}
                          </button>
                        </TooltipTrigger>
                        <TooltipContent>
                          {name} ·{" "}
                          {policy === "ask"
                            ? "需审批"
                            : policy === "deny"
                              ? "策略拒绝"
                              : "直接允许"}
                        </TooltipContent>
                      </Tooltip>
                    )
                  })}
                </div>
              </div>
            )
          })}
        </div>
      </CollapsibleContent>
    </Collapsible>
  )
}
