import * as React from "react"
import { cva, type VariantProps } from "class-variance-authority"
import { cn } from "@/lib/utils"
import { Slot } from "radix-ui"

const buttonVariants = cva(
  "inline-flex shrink-0 items-center justify-center gap-1.5 rounded-sm text-xs font-medium leading-4 whitespace-nowrap outline-none focus-visible:border-primary disabled:pointer-events-none disabled:opacity-50 aria-invalid:border-destructive/50 [&_svg]:pointer-events-none [&_svg]:block [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-3.5",
  {
    variants: {
      variant: {
        default: "iris-primary bg-primary text-primary-foreground",
        destructive:
          "border border-destructive/25 bg-destructive/[0.08] text-destructive hover:bg-destructive/[0.14] focus-visible:border-destructive/40",
        outline:
          "border border-input bg-card text-foreground hover:border-muted-foreground/30 hover:bg-muted/60",
        secondary:
          "bg-secondary/80 text-secondary-foreground hover:bg-secondary",
        ghost:
          "hover:bg-muted hover:text-foreground",
        link: "text-primary underline-offset-4 hover:underline",
      },
      size: {
        default: "h-action gap-1.5 px-3 text-xs has-[>svg]:px-2.5",
        xs: "h-6 gap-1 px-2 text-caption has-[>svg]:px-1.5 [&_svg:not([class*='size-'])]:size-3",
        sm: "h-action gap-1.5 px-2.5 text-xs has-[>svg]:px-2",
        lg: "h-8 px-3 text-xs",
        icon: "size-8 p-0",
        "icon-xs": "size-[22px] p-0 [&_svg:not([class*='size-'])]:size-3",
        "icon-sm": "size-[28px] p-0",
        "icon-lg": "size-9 p-0",
      },
    },
    defaultVariants: {
      variant: "default",
      size: "default",
    },
  }
)

function Button({
  className,
  variant = "default",
  size = "default",
  asChild = false,
  ...props
}: React.ComponentProps<"button"> &
  VariantProps<typeof buttonVariants> & {
    asChild?: boolean
  }) {
  const Comp = asChild ? Slot.Root : "button"

  return (
    <Comp
      data-slot="button"
      data-variant={variant}
      data-size={size}
      className={cn(buttonVariants({ variant, size, className }))}
      {...props}
    />
  )
}

export { Button, buttonVariants }
