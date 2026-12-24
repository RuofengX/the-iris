import { clsx, type ClassValue } from "clsx"
import { extendTailwindMerge } from "tailwind-merge"

// 与 index.css 的自定义字号、控件尺寸同步，避免被当作颜色或重复尺寸合并。
const twMerge = extendTailwindMerge({
  extend: { theme: { text: ["caption", "reading"], spacing: ["action"] } },
})

export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs))
}
