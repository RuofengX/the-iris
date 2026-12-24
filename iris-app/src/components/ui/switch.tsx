import { Switch as SwitchPrimitive } from "radix-ui"
import * as React from "react"
import { cn } from "@/lib/utils"

function Switch({
  className,
  ...props
}: React.ComponentProps<typeof SwitchPrimitive.Root>) {
  return (
    <SwitchPrimitive.Root
      data-slot="switch"
      className={cn(
        "peer inline-flex h-[18px] w-8 shrink-0 cursor-pointer items-center rounded-sm bg-muted-foreground/30 p-[2px] dark:bg-white/[0.14] transition-[background-color,border-color,box-shadow] duration-150 outline-none hover:bg-muted-foreground/35 focus-visible:ring-2 focus-visible:ring-primary/25 focus-visible:ring-offset-1 focus-visible:ring-offset-background disabled:cursor-not-allowed disabled:opacity-50 data-[state=checked]:bg-primary data-[state=checked]:hover:bg-primary/90",
        className
      )}
      {...props}
    >
      <SwitchPrimitive.Thumb
        data-slot="switch-thumb"
        className="pointer-events-none block size-3.5 rounded-[2px] bg-card shadow-xs transition-transform duration-150 ease-out data-[state=unchecked]:translate-x-0 data-[state=checked]:translate-x-[14px]"
      />
    </SwitchPrimitive.Root>
  )
}

export { Switch }
