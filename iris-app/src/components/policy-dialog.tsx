// 策略弹窗：右上角「策略」按钮打开。可切换当前策略集、另存为新策略集。
// 策略集是「工具名 → allow / ask / deny」的映射；`*` 是没列出的工具的默认值。

import { useEffect, useState } from "react"
import { ShieldCheckIcon } from "lucide-react"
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
import { cn } from "@/lib/utils"
import type { AppState, PolicyValue } from "@/lib/types"

export type PolicyDialogProps = {
  open: boolean
  state: AppState | null
  onOpenChange: (open: boolean) => void
  onSelect: (name: string) => void
  onSave: (name: string, tools: Record<string, PolicyValue>) => void
}

const POLICY_LABELS: Record<PolicyValue, string> = {
  allow: "允许",
  ask: "询问",
  deny: "拒绝",
}

const PRESET_LABELS: Record<string, string> = {
  strict: "严格：本机工具几乎全拒",
  standard: "标准：本机工具逐条审批",
  relaxed: "宽松：只有改设置要审批",
  open: "全放行：不审批",
}

export function PolicyDialog({
  open,
  state,
  onOpenChange,
  onSelect,
  onSave,
}: PolicyDialogProps) {
  const [name, setName] = useState("")
  const sets = state ? Object.keys(state.policy.sets) : []
  const active = state?.policy.active ?? ""
  const activeSet = state?.policy.sets[active] ?? {}
  const toolNames = state
    ? Object.values(state.groups).flat().filter((tool) => tool !== "*")
    : []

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
    // 另存：把当前策略集的内容原样拷成一个新的策略集。
    onSave(trimmed, activeSet)
    setName("")
  }

  function policyFor(tool: string): PolicyValue {
    return activeSet[tool] ?? activeSet["*"] ?? "allow"
  }

  return (
    <Dialog onOpenChange={onOpenChange} open={open}>
      <DialogContent className="sm:max-w-2xl">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <ShieldCheckIcon className="size-4" />
            策略
          </DialogTitle>
          <DialogDescription>
            选一套策略集决定每个工具是允许、要审批还是拒绝。模型可以新建策略集，但不能自己应用它。
          </DialogDescription>
        </DialogHeader>

        <div className="flex flex-col gap-4">
          <div className="flex flex-col gap-1.5">
            <p className="font-medium text-xs">选择策略集</p>
            <div className="flex flex-col gap-1.5">
              {sets.map((key) => (
                <button
                  className={cn(
                    "flex cursor-pointer items-center justify-between rounded-md border px-3 py-2 text-left text-sm transition-colors hover:bg-accent",
                    key === active && "border-primary bg-primary/5"
                  )}
                  key={key}
                  onClick={() => onSelect(key)}
                  type="button"
                >
                  <span>
                    <span className="font-medium">{key}</span>
                    <span className="ml-2 text-muted-foreground text-xs">
                      {PRESET_LABELS[key] ?? "自定义"}
                    </span>
                  </span>
                  {key === active && (
                    <span className="text-muted-foreground text-xs">当前</span>
                  )}
                </button>
              ))}
            </div>
          </div>

          {state && (
            <div className="flex flex-col gap-1.5">
              <p className="font-medium text-xs">
                当前策略集「{active}」逐条状态
              </p>
              <div className="flex max-h-56 flex-wrap gap-1.5 overflow-auto rounded-md border p-2">
                {toolNames.map((tool) => {
                  const value = policyFor(tool)
                  return (
                    <span
                      className={cn(
                        "rounded-full border px-2 py-0.5 font-mono text-[11px]",
                        value === "allow" && "text-muted-foreground",
                        value === "ask" && "border-amber-500/60 text-amber-700 dark:text-amber-400",
                        value === "deny" && "border-destructive/60 text-destructive"
                      )}
                      key={tool}
                      title={`${tool}：${POLICY_LABELS[value]}`}
                    >
                      {tool} · {POLICY_LABELS[value]}
                    </span>
                  )
                })}
              </div>
            </div>
          )}

          <div className="flex flex-col gap-1.5">
            <p className="font-medium text-xs">另存为新策略集</p>
            <div className="flex gap-2">
              <Input
                onChange={(event) => setName(event.target.value)}
                placeholder="新策略集名称"
                value={name}
              />
              <Button onClick={save} type="button" variant="outline">
                保存
              </Button>
            </div>
            <p className="text-muted-foreground text-[11px]">
              会复制当前策略集「{active}」的全部条目。
            </p>
          </div>
        </div>

        <DialogFooter>
          <DialogClose asChild>
            <Button type="button" variant="outline">
              关闭
            </Button>
          </DialogClose>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
