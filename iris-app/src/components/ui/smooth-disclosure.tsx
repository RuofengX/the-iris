// 通用平滑折叠容器：CSS Grid 0fr -> 1fr 插值高度，不测量像素、不随开关卸载 DOM，
// 内容折行变化或宽度动画同时进行时也不会测错高度导致跳变（崩裂）。
// 用法：open 控制开合；instant=true 用于「自动收起」（如过程分段结束立即收起）时跳过过渡。

import type { ReactNode } from "react"
import { cn } from "@/lib/utils"

export type SmoothDisclosureProps = {
  open: boolean
  children: ReactNode
  className?: string
  innerClassName?: string
  /** 跳过展开/收起过渡（自动状态切换使用）。 */
  instant?: boolean
}

export function SmoothDisclosure({
  open,
  children,
  className,
  innerClassName,
  instant = false,
}: SmoothDisclosureProps) {
  return (
    <div
      aria-hidden={!open}
      className={cn(
        "smooth-disclosure grid",
        open && "is-open",
        instant && "smooth-disclosure-instant",
        className
      )}
      data-state={open ? "open" : "closed"}
      inert={open ? undefined : true}
    >
      <div className={cn("min-h-0 min-w-0 overflow-hidden", innerClassName)}>
        <div className="smooth-disclosure-inner">{children}</div>
      </div>
    </div>
  )
}
