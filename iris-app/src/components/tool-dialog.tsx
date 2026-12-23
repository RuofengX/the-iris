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
  strict: "本机执行关闭，只读与查询需确认",
  standard: "本机与外部写操作需确认，沙箱默认放行",
  relaxed: "仅修改配置需确认",
  open: "所有工具直接执行",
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
      {/*
        统一格线（以 DialogContent 的 p-6 = 24px 为左边线）：
        - 小节标题 / 策略集卡片外框 / 输入框左边框 / 工具列表框外框左缘：均为 24px
        - 卡片内文字、输入框内文字、工具行文字：边框 1px + 内边距 12px = 37px
      */}
      <DialogContent className="flex max-h-[85dvh] flex-col gap-4 sm:max-w-2xl">
        <DialogHeader className="shrink-0">
          <DialogTitle className="flex items-center gap-2">
            <BlocksIcon className="size-4 stroke-[1.5]" />
            工具与策略
          </DialogTitle>
          <DialogDescription>
            开：直接执行；审查：先询问你；关：停用工具。修改仅对当前策略集生效。
          </DialogDescription>
        </DialogHeader>

        {state && (
          <div className="flex min-h-0 flex-1 flex-col gap-4">
            {/* 策略集切换 */}
            <div className="flex shrink-0 flex-col gap-1.5">
              <p className="flex items-center gap-1.5 font-medium text-xs leading-none">
                <ShieldCheckIcon className="size-3.5 stroke-[1.5]" />
                策略集
              </p>
              <div className="grid grid-cols-2 gap-1.5">
                {sets.map((key) => (
                  <button
                    className={
                      "cursor-pointer rounded-[4px] border px-3 py-2 text-left text-xs transition-colors hover:bg-accent " +
                      (key === active ? "border-primary bg-primary/5" : "")
                    }
                    key={key}
                    onClick={() => onSelectPolicy(key)}
                    type="button"
                  >
                    <span className="flex items-center justify-between gap-2">
                      <span className="font-medium leading-4">{key}</span>
                      {key === active && (
                        <span className="text-[11px] text-muted-foreground leading-4">
                          当前
                        </span>
                      )}
                    </span>
                    <span className="mt-1 block text-muted-foreground text-[11px] leading-4">
                      {PRESET_HINTS[key] ?? "自定义"}
                    </span>
                  </button>
                ))}
              </div>
              {/* 输入框与另存按钮同高 32px、垂直居中、间隙 8px。 */}
              <div className="flex items-center gap-2">
                <Input
                  className="h-8 text-xs"
                  onChange={(event) => setName(event.target.value)}
                  placeholder="新策略集名称"
                  value={name}
                />
                <Button
                  className="h-8 shrink-0"
                  onClick={save}
                  size="sm"
                  type="button"
                  variant="outline"
                >
                  另存为策略集
                </Button>
              </div>
            </div>

            {/* 工具长列表：滚轮上下滚动。边框 1px + p-3 与上方卡片同一内缩；细滚动条减少右侧占地。 */}
            <div className="min-h-0 flex-1 overflow-y-auto rounded-[6px] border p-3 [scrollbar-width:thin]">
              <ToolBento
                onChangeGroup={onSetGroup}
                onChangeTool={onSetTool}
                state={state}
              />
            </div>
          </div>
        )}

        {/* 底部按钮右缘与列表框右缘同线（均距弹窗右缘 24px）。 */}
        <DialogFooter className="shrink-0">
          <DialogClose asChild>
            <Button className="h-8" type="button" variant="outline">
              完成
            </Button>
          </DialogClose>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
