// 工具弹窗：右上角「工具」按钮打开，工具开关与安全策略（策略集）合成一个窗口。
// 上面是当前策略集切换 + 另存，下面是可滚动的工具长列表（三元状态：开 / 审查 / 关）。

import { useEffect, useState } from "react"
import { Grid2X2Icon, ShieldCheckIcon } from "@/components/icons"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"
import { policyForSet } from "@/lib/policy"
import { ToolBento } from "@/components/tool-bento"
import type { AppState, PolicyValue } from "@/lib/types"

export type ToolDialogProps = {
  open: boolean
  state: AppState | null
  onOpenChange: (open: boolean) => void
  onSelectPolicy: (name: string) => void
  onSavePolicy: (name: string, tools: Record<string, PolicyValue>) => void
  /** 改当前策略集里单个工具的三元状态。 */
  onSetTool: (tool: string, value: PolicyValue) => void
  /** 批量改当前策略集里一组工具的状态。 */
  onSetGroup: (tools: string[], value: PolicyValue) => void
}

export function ToolDialog({
  open,
  state,
  onOpenChange,
  onSelectPolicy,
  onSavePolicy,
  onSetTool,
  onSetGroup,
}: ToolDialogProps) {
  const [name, setName] = useState("")
  const active = state?.policy.active ?? ""
  const sets = state ? Object.keys(state.policy.sets) : []
  const activeSet = state?.policy.sets[active] ?? {}

  const counts = { allow: 0, ask: 0, off: 0 }
  for (const tool of state?.tools ?? []) counts[policyForSet(activeSet, tool.name)]++

  useEffect(() => {
    if (open) {
      setName(`${active}-custom`)
    }
  }, [open, active])

  function save() {
    const trimmed = name.trim()
    if (!trimmed) {
      return
    }
    // 另存：把当前策略集的内容原样拷成新的策略集。
    onSavePolicy(trimmed, activeSet)
    setName(`${trimmed}-copy`)
  }

  return (
    <Dialog onOpenChange={onOpenChange} open={open}>
      <DialogContent className="flex max-h-[85dvh] flex-col gap-3 sm:max-w-[720px]">
        <DialogHeader className="shrink-0">
          <DialogTitle className="flex items-center gap-2">
            <Grid2X2Icon className="size-3.5 text-primary" />
            工具与策略
          </DialogTitle>
          <DialogDescription>
            仅影响本机会话，修改立即生效。远程会话权限请在「设备与配对」中设置。
          </DialogDescription>
        </DialogHeader>

        {state && (
          <div className="flex min-h-0 flex-1 flex-col gap-3">
            <div className="flex shrink-0 flex-col gap-2">
              <div className="flex items-center gap-2 text-caption leading-4">
                <span className="flex shrink-0 items-center gap-1 font-medium text-foreground">
                  <ShieldCheckIcon className="size-3" />
                  策略集
                </span>
                <span className="truncate text-muted-foreground">
                  直接执行 {counts.allow} · 审查 {counts.ask} · 关闭 {counts.off}
                </span>
              </div>
              <div className="flex items-center gap-2">
                <Select onValueChange={onSelectPolicy} value={active}>
                  <SelectTrigger aria-label="选择策略集" className="h-action min-w-0 flex-1 font-mono text-xs">
                    <SelectValue placeholder="选择策略集" />
                  </SelectTrigger>
                  <SelectContent>
                    {sets.map((key) => (
                      <SelectItem key={key} value={key}>
                        {key}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
                <Input
                  aria-label="新策略集名称"
                  className="h-action w-40 shrink-0 text-xs"
                  onChange={(event) => setName(event.target.value)}
                  placeholder="新策略集名称"
                  value={name}
                />
                <Button
                  className="h-action shrink-0 px-3 text-xs"
                  disabled={!name.trim()}
                  onClick={save}
                  size="sm"
                  type="button"
                  variant="outline"
                >
                  另存为
                </Button>
              </div>
            </div>

            <div className="min-h-0 flex-1 overflow-y-auto rounded-lg border border-border/60 bg-card/60">
              <ToolBento
                onChangeGroup={onSetGroup}
                onChangeTool={onSetTool}
                policy={activeSet}
                tools={state.tools}
              />
            </div>
          </div>
        )}

        <DialogFooter className="shrink-0">
          <DialogClose asChild>
            <Button className="h-action px-4" size="sm" type="button" variant="default">
              完成
            </Button>
          </DialogClose>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
