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
        "peer inline-flex h-[18px] w-8 shrink-0 cursor-pointer items-center rounded-sm p-[2px] transition-[background-color,border-color,box-shadow] duration-150 outline-none focus-visible:ring-2 focus-visible:ring-primary/25 focus-visible:ring-offset-1 focus-visible:ring-offset-background disabled:cursor-not-allowed disabled:opacity-50 data-[state=unchecked]:bg-muted-foreground/30 data-[state=unchecked]:hover:bg-muted-foreground/40 data-[state=unchecked]:active:bg-muted-foreground/50 data-[state=checked]:bg-primary data-[state=checked]:hover:bg-primary data-[state=checked]:active:bg-[color-mix(in_srgb,var(--primary)_85%,black)]",
        className
      )}
      {...props}
    >
      <SwitchPrimitive.Thumb
        data-slot="switch-thumb"
        className="pointer-events-none block size-3.5 rounded-[2px] shadow-xs transition-transform duration-150 ease-out data-[state=unchecked]:bg-card data-[state=unchecked]:ring-1 data-[state=unchecked]:ring-foreground/15 data-[state=checked]:bg-primary-foreground data-[state=unchecked]:translate-x-0 data-[state=checked]:translate-x-[14px]"
      />
    </SwitchPrimitive.Root>
  )
}

export { Switch }
