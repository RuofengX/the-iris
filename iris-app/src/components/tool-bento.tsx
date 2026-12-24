// 工具长列表：每类工具一个大标题，下面一行一个工具（名字 + 说明 + 三元切换）。
// 弹窗里可滚动；三元状态是开 / 审查 / 关，就是当前策略集里的策略值。

import { Button } from "@/components/ui/button"
import {
  GROUP_LABELS,
  POLICY_HINTS,
  POLICY_LABELS,
  policyForSet,
  toolGroupsOf,
} from "@/lib/policy"
import { cn } from "@/lib/utils"
import type { PolicyValue, ToolInfo } from "@/lib/types"

const OPTIONS: PolicyValue[] = ["allow", "ask", "off"]

const ACTIVE_SEGMENT: Record<PolicyValue, string> = {
  allow:
    "bg-card text-primary shadow-xs ring-1 ring-border/60 hover:bg-card hover:text-primary",
  ask: "bg-card text-amber-700 shadow-xs ring-1 ring-border/60 hover:bg-card hover:text-amber-700 dark:text-amber-300 dark:hover:text-amber-300",
  off:
    "bg-card text-muted-foreground shadow-xs ring-1 ring-border/60 hover:bg-card hover:text-foreground",
}

export type ToolBentoProps = {
  tools: ToolInfo[]
  /** 当前生效的策略表（本地策略集或某对端的 tool_policy）。 */
  policy: Record<string, PolicyValue>
  /** 未列出工具的默认行为；对端会话默认 `off`。 */
  fallback?: PolicyValue
  onChangeTool: (tool: string, value: PolicyValue) => void
  onChangeGroup: (tools: string[], value: PolicyValue) => void
}

export function ToolBento({
  tools,
  policy,
  fallback = "allow",
  onChangeTool,
  onChangeGroup,
}: ToolBentoProps) {
  const groups = toolGroupsOf(tools)

  return (
    <div className="flex flex-col">
      {groups.map(([group, tools]) => (
        <section className="flex flex-col" key={group}>
          <div className="sticky top-0 z-10 flex h-9 items-center justify-between gap-2 border-b border-border/60 bg-popover px-4 backdrop-blur-md">
            <h3 className="text-xs font-medium leading-4">
              {GROUP_LABELS[group] ?? group}
            </h3>
            <div className="flex items-center gap-0.5 rounded-md border border-transparent p-0.5">
              {OPTIONS.map((value) => (
                <Button
                  className="h-6 w-[52px] rounded-sm px-0 text-caption font-normal text-muted-foreground transition-colors duration-150 hover:bg-muted/60 hover:text-foreground"
                  key={value}
                  aria-label={`${GROUP_LABELS[group] ?? group}：全部${POLICY_LABELS[value]}`}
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
                  全部{POLICY_LABELS[value]}
                </Button>
              ))}
            </div>
          </div>
          <ul className="flex flex-col">
            {tools.map((tool) => {
              const current = policyForSet(policy, tool.name, fallback)
              return (
                <li
                  className="flex items-center justify-between gap-4 border-b border-border/50 px-4 py-2.5 transition-colors duration-150 last:border-b-0 hover:bg-muted/30"
                  key={tool.name}
                >
                  <div className="min-w-0 wrap-anywhere">
                    <p className="font-mono text-xs leading-4 text-foreground">{tool.name}</p>
                    {tool.description ? (
                      <p className="mt-0.5 text-caption leading-4 text-muted-foreground">{tool.description}</p>
                    ) : null}
                  </div>
                  <div
                    aria-label={`${tool.name} 状态`}
                    className="inline-flex shrink-0 items-center gap-0.5 rounded-md border border-border/50 bg-muted/60 p-0.5"
                    role="group"
                  >
                    {OPTIONS.map((value) => (
                      <Button
                        aria-pressed={current === value}
                        className={cn(
                          "h-6 w-[52px] rounded-sm px-0 text-caption font-normal leading-4 shadow-none transition-[color,background-color,box-shadow] duration-150",
                          current === value
                            ? ACTIVE_SEGMENT[value]
                            : "text-muted-foreground hover:bg-foreground/[0.04] hover:text-foreground"
                        )}
                        key={value}
                        onClick={() => onChangeTool(tool.name, value)}
                        size="xs"
                        title={POLICY_HINTS[value]}
                        type="button"
                        variant="ghost"
                      >
                        {POLICY_LABELS[value]}
                      </Button>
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
