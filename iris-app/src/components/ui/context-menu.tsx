import * as React from "react"
import { ContextMenu as ContextMenuPrimitive } from "radix-ui"
import { cn } from "@/lib/utils"

const ContextMenu = ContextMenuPrimitive.Root
const ContextMenuTrigger = ContextMenuPrimitive.Trigger

/**
 * 全局右键菜单底层：与 DropdownMenu 共用同一套浮层 token 与几何（data-slot、圆角、内边距、阴影、
 * 菜单项间距与图标槽），并接入 lumon-flat / lumen 的浮层覆盖规则，避免两套菜单看起来不是同一个组件。
 */
function ContextMenuContent({
  className,
  ...props
}: React.ComponentProps<typeof ContextMenuPrimitive.Content>) {
  return (
    <ContextMenuPrimitive.Portal>
      <ContextMenuPrimitive.Content
        data-slot="context-menu-content"
        sideOffset={4}
        className={cn(
          "pop-motion z-[100] max-h-(--radix-context-menu-content-available-height) min-w-[11rem] overflow-x-hidden overflow-y-auto rounded-[4px] border border-border/70 bg-popover p-1 text-popover-foreground shadow-md outline-none",
          className
        )}
        {...props}
      />
    </ContextMenuPrimitive.Portal>
  )
}

/**
 * 菜单项：与 DropdownMenuItem 同高同内边距（h-7 / px-2 / gap-1.5 / 12px），
 * 图标统一 block + 14px + muted 色，悬停走 accent 底与 accent 字色。
 */
function ContextMenuItem({
  className,
  variant = "default",
  ...props
}: React.ComponentProps<typeof ContextMenuPrimitive.Item> & {
  variant?: "default" | "destructive"
}) {
  return (
    <ContextMenuPrimitive.Item
      data-variant={variant}
      className={cn(
        "relative flex h-6 cursor-default items-center gap-1.5 rounded-[3px] px-2 text-xs leading-4 outline-hidden select-none transition-colors duration-100 focus:bg-accent focus:text-accent-foreground data-[disabled]:pointer-events-none data-[disabled]:opacity-50 data-[variant=destructive]:text-destructive data-[variant=destructive]:focus:bg-destructive/10 data-[variant=destructive]:focus:text-destructive [&_svg]:pointer-events-none [&_svg]:block [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-3.5 [&_svg:not([class*='text-'])]:text-muted-foreground data-[variant=destructive]:*:[svg]:text-destructive!",
        className
      )}
      {...props}
    />
  )
}

function ContextMenuSeparator({ className, ...props }: React.ComponentProps<typeof ContextMenuPrimitive.Separator>) {
  return <ContextMenuPrimitive.Separator className={cn("-mx-1 my-0.5 h-px bg-border", className)} {...props} />
}

function ContextMenuShortcut({ className, ...props }: React.ComponentProps<"span">) {
  return <span className={cn("ml-auto shrink-0 pl-4 text-caption tracking-wider text-muted-foreground", className)} {...props} />
}

export {
  ContextMenu,
  ContextMenuTrigger,
  ContextMenuContent,
  ContextMenuItem,
  ContextMenuSeparator,
  ContextMenuShortcut,
}
