import * as React from "react"
import { cva, type VariantProps } from "class-variance-authority"
import { cn } from "@/lib/utils"
import { Slot } from "radix-ui"

const badgeVariants = cva(
  "inline-flex h-5 w-fit shrink-0 items-center justify-center gap-1 overflow-hidden rounded-sm border border-transparent px-1.5 py-0 text-caption leading-4 font-medium whitespace-nowrap transition-[color,background-color,border-color] duration-150 focus-visible:border-primary/60 focus-visible:ring-2 focus-visible:ring-primary/15 focus-visible:outline-none aria-invalid:border-destructive/50 [&>svg]:pointer-events-none [&>svg]:block [&>svg]:size-2.5 [&>svg]:shrink-0",
  {
    variants: {
      variant: {
        default: "bg-muted text-foreground/85",
        secondary: "bg-secondary text-secondary-foreground",
        destructive: "border-destructive/20 bg-destructive/[0.06] text-destructive",
        outline: "border-border/60 bg-card/50 text-muted-foreground",
        ghost: "bg-transparent text-muted-foreground",
        link: "h-auto text-primary underline-offset-4 [a&]:hover:underline",
      },
    },
    defaultVariants: {
      variant: "default",
    },
  }
)

function Badge({
  className,
  variant = "default",
  asChild = false,
  ...props
}: React.ComponentProps<"span"> &
  VariantProps<typeof badgeVariants> & { asChild?: boolean }) {
  const Comp = asChild ? Slot.Root : "span"

  return (
    <Comp
      data-slot="badge"
      data-variant={variant}
      className={cn(badgeVariants({ variant }), className)}
      {...props}
    />
  )
}

export { Badge, badgeVariants }
