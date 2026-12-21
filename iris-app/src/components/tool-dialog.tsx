// 工具弹窗：右上角「工具」按钮打开，工具开关与安全策略（策略集）合成一个窗口。
// 上面是当前策略集切换 + 另存，下面是可滚动的工具长列表（三元状态：开 / 审查 / 关）。

import { useEffect, useState } from "react"
import { BlocksIcon, ShieldCheckIcon } from "lucide-react"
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
import { ToolBento } from "@/components/tool-bento"
import type { AppState, PolicyValue } from "@/lib/types"

const PRESET_HINTS: Record<string, string> = {
  strict: "本机写入与 shell 关，本机读取需审查",
  standard: "本机全部需审查",
  relaxed: "只有改设置要审查",
  open: "全部开，不审查",
}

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
      <DialogContent className="flex max-h-[85dvh] flex-col gap-4 sm:max-w-2xl">
        <DialogHeader className="shrink-0">
          <DialogTitle className="flex items-center gap-2">
            <BlocksIcon className="size-4" />
            工具与策略
          </DialogTitle>
          <DialogDescription>
            每个工具有三种状态：开（直接执行）、审查（调用前弹审批）、关（不交给模型）。
            一组工具的状态就是一套策略集；模型可以新建策略集，但不能自己应用它。
          </DialogDescription>
        </DialogHeader>

        {state && (
          <div className="flex min-h-0 flex-1 flex-col gap-4">
            {/* 策略集切换 */}
            <div className="flex shrink-0 flex-col gap-1.5">
              <p className="flex items-center gap-1.5 font-medium text-xs">
                <ShieldCheckIcon className="size-3.5" />
                策略集
              </p>
              <div className="grid grid-cols-2 gap-1.5">
                {sets.map((key) => (
                  <button
                    className={
                      "cursor-pointer rounded-md border px-2.5 py-1.5 text-left text-xs transition-colors hover:bg-accent " +
                      (key === active ? "border-primary bg-primary/5" : "")
                    }
                    key={key}
                    onClick={() => onSelectPolicy(key)}
                    type="button"
                  >
                    <span className="flex items-center justify-between gap-2">
                      <span className="font-medium">{key}</span>
                      {key === active && (
                        <span className="text-[11px] text-muted-foreground">
                          当前
                        </span>
                      )}
                    </span>
                    <span className="mt-0.5 block text-muted-foreground text-[11px]">
                      {PRESET_HINTS[key] ?? "自定义"}
                    </span>
                  </button>
                ))}
              </div>
              <div className="flex gap-2">
                <Input
                  className="h-8 text-xs"
                  onChange={(event) => setName(event.target.value)}
                  placeholder="新策略集名称"
                  value={name}
                />
                <Button
                  className="shrink-0"
                  onClick={save}
                  size="sm"
                  type="button"
                  variant="outline"
                >
                  另存为策略集
                </Button>
              </div>
            </div>

            {/* 工具长列表：滚轮上下滚动 */}
            <div className="min-h-0 flex-1 overflow-y-auto rounded-md border px-3 py-2">
              <ToolBento
                onChangeGroup={onSetGroup}
                onChangeTool={onSetTool}
                state={state}
              />
            </div>
          </div>
        )}

        <DialogFooter className="shrink-0">
          <DialogClose asChild>
            <Button type="button" variant="outline">
              完成
            </Button>
          </DialogClose>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
