// 工具长列表：每类工具一个大标题，下面一行一个工具（名字 + 说明 + 三元切换）。
// 弹窗里可滚动；三元状态是开 / 审查 / 关，就是当前策略集里的策略值。

import { Button } from "@/components/ui/button"
import {
  GROUP_LABELS,
  POLICY_HINTS,
  POLICY_LABELS,
  policyFor,
  toolGroups,
} from "@/lib/policy"
import { cn } from "@/lib/utils"
import type { AppState, PolicyValue } from "@/lib/types"

const OPTIONS: PolicyValue[] = ["allow", "ask", "off"]

// 三态分段控件统一尺寸：整组 h-6（24px），每段最小宽 40px，文字 11px 不额外撑高。
// 分段按钮必须用 important 圆角归零：index.css 里有 `button { border-radius: 4px !important }`，
// 类选择器（0,1,0）同权重下比元素选择器（0,0,1）高，能覆盖它，让圆角只留在最外层组上。
const SEGMENT_BASE =
  "inline-flex min-w-[40px] cursor-pointer items-center justify-center px-2 text-[11px] leading-none transition-colors rounded-none!"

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

  return (
    <div className="flex flex-col gap-4">
      {groups.map(([group, tools]) => (
        <section className="flex flex-col gap-1" key={group}>
          {/* 行头：标题与三个批量按钮同一个垂直中心（items-center），按钮统一 h-6。 */}
          <div className="flex items-center justify-between gap-2 border-b pb-1.5">
            <h3 className="font-medium text-sm leading-none">
              {GROUP_LABELS[group] ?? group}
            </h3>
            <div className="flex items-center gap-1">
              {OPTIONS.map((value) => (
                <Button
                  className="h-6 px-2 text-[11px] leading-none text-muted-foreground"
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
                  全部{POLICY_LABELS[value]}
                </Button>
              ))}
            </div>
          </div>
          <ul className="flex flex-col">
            {tools.map((tool) => {
              const current = policyFor(state, tool.name)
              return (
                // items-center：左侧名称 + 说明两行文字块与右侧三态控件共用一个垂直中心。
                <li
                  className="flex items-center justify-between gap-4 border-b border-border/50 py-2 last:border-b-0"
                  key={tool.name}
                >
                  <div className="min-w-0">
                    <p className="font-mono text-xs leading-4">{tool.name}</p>
                    {tool.description ? (
                      <p className="mt-0.5 text-muted-foreground text-xs leading-4">{tool.description}</p>
                    ) : null}
                  </div>
                  {/* 分段控件：整组固定 h-6，圆角只在最外层 6px，段间 1px 竖线。 */}
                  <div
                    aria-label={`${tool.name} 状态`}
                    className="flex h-6 shrink-0 items-stretch overflow-hidden rounded-[6px] border"
                    role="group"
                  >
                    {OPTIONS.map((value, index) => (
                      <button
                        aria-pressed={current === value}
                        className={cn(
                          SEGMENT_BASE,
                          index > 0 && "border-l border-border/60",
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
