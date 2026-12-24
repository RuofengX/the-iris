import { cn } from "@/lib/utils"
import { Loader2Icon } from "@/components/icons"

function Spinner({ className }: { className?: string }) {
  return (
    <span role="status" aria-label="Loading" className="inline-flex">
      <Loader2Icon className={cn("size-4 animate-spin", className)} />
    </span>
  )
}

export { Spinner }
