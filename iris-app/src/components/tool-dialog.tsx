// 工具开关弹窗：右上角「工具」按钮打开，内容是便当盒（按组分格的小方块）。

import { BlocksIcon } from "lucide-react"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { ToolBento } from "@/components/tool-bento"
import type { AppState } from "@/lib/types"

export type ToolDialogProps = {
  open: boolean
  state: AppState | null
  onOpenChange: (open: boolean) => void
  onChange: (tools: Record<string, boolean>) => void
}

export function ToolDialog({
  open,
  state,
  onOpenChange,
  onChange,
}: ToolDialogProps) {
  return (
    <Dialog onOpenChange={onOpenChange} open={open}>
      <DialogContent className="sm:max-w-2xl">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <BlocksIcon className="size-4" />
            工具
          </DialogTitle>
          <DialogDescription>
            打开的工具会交给模型；关掉的不进入本轮请求。带盾牌标记的工具按当前策略需要审批。
          </DialogDescription>
        </DialogHeader>
        {state && <ToolBento onChange={onChange} state={state} />}
      </DialogContent>
    </Dialog>
  )
}
