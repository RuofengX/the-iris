// 工具长列表：每类工具一个大标题，下面一行一个工具（名字 + 说明 + 三元切换）。
// 弹窗里可滚动；三元状态是开 / 审查 / 关，就是当前策略集里的策略值。

import { Button } from "@/components/ui/button"
import {
  GROUP_LABELS,
  POLICY_HINTS,
  POLICY_LABELS,
  countOpen,
  policyFor,
  toolGroups,
} from "@/lib/policy"
import { cn } from "@/lib/utils"
import type { AppState, PolicyValue } from "@/lib/types"

const OPTIONS: PolicyValue[] = ["allow", "ask", "off"]

export type ToolBentoProps = {
  state: AppState
  onChangeTool: (tool: string, value: PolicyValue) => void
  onChangeGroup: (tools: string[], value: PolicyValue) => void
}

export function ToolBento({
  state,
  onChangeTool,
  onChangeGroup,
}: ToolBentoProps) {
  const groups = toolGroups(state)
  const all = state.tools
  const open = countOpen(state, all)

  return (
    <div className="flex flex-col gap-5">
      <p className="text-muted-foreground text-xs">
        {open} / {all.length} 个工具不是「关」
      </p>
      {groups.map(([group, tools]) => (
        <section className="flex flex-col gap-1" key={group}>
          <div className="flex items-center justify-between gap-2 border-b pb-1.5">
            <h3 className="font-medium text-sm">
              {GROUP_LABELS[group] ?? group}
            </h3>
            <div className="flex items-center gap-1">
              {OPTIONS.map((value) => (
                <Button
                  className="h-6 px-2 text-[11px] text-muted-foreground"
                  key={value}
                  onClick={() =>
                    onChangeGroup(
                      tools.map((tool) => tool.name),
                      value
                    )
                  }
                  size="xs"
                  type="button"
                  variant="ghost"
                >
                  全设「{POLICY_LABELS[value]}」
                </Button>
              ))}
            </div>
          </div>
          <ul className="flex flex-col">
            {tools.map((tool) => {
              const current = policyFor(state, tool.name)
              return (
                <li
                  className="flex items-start justify-between gap-4 border-b border-border/50 py-2 last:border-b-0"
                  key={tool.name}
                >
                  <div className="min-w-0">
                    <p className="font-mono text-xs">{tool.name}</p>
                    <p className="mt-0.5 text-muted-foreground text-xs">
                      {tool.description || "（无说明）"}
                    </p>
                  </div>
                  <div
                    aria-label={`${tool.name} 状态`}
                    className="flex shrink-0 overflow-hidden rounded-md border"
                    role="group"
                  >
                    {OPTIONS.map((value) => (
                      <button
                        aria-pressed={current === value}
                        className={cn(
                          "cursor-pointer px-2 py-0.5 text-[11px] transition-colors",
                          current === value
                            ? value === "allow"
                              ? "bg-emerald-600 text-white"
                              : value === "ask"
                                ? "bg-amber-500 text-white"
                                : "bg-muted-foreground text-background"
                            : "text-muted-foreground hover:bg-accent"
                        )}
                        key={value}
                        onClick={() => onChangeTool(tool.name, value)}
                        title={POLICY_HINTS[value]}
                        type="button"
                      >
                        {POLICY_LABELS[value]}
                      </button>
                    ))}
                  </div>
                </li>
              )
            })}
          </ul>
        </section>
      ))}
    </div>
  )
}
