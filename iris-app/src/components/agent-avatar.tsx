import { Icon } from "@iconify/react"
import { BotIcon } from "@/components/icons"
import { EMOJI_FONT_FAMILY, isAvatarPresetIcon } from "@/lib/agent-icon"
import avatarIconData from "@/lib/avatar-icons.json"
import { cn } from "@/lib/utils"

type SvgBody = { body: string; width: number; height: number }
const PRESET_SVG = avatarIconData as Record<string, SvgBody>

const BOX_SIZE = {
  xs: "size-5 rounded-[var(--control-radius)] text-[11px]",
  sm: "size-6 rounded-[var(--control-radius)] text-xs",
  md: "size-10 rounded-[var(--radius)] text-xl",
  lg: "size-12 rounded-[var(--radius)] text-2xl",
} as const

const SVG_PX = {
  xs: 13,
  sm: 15,
  md: 22,
  lg: 27,
} as const

const BOT_SIZE = {
  xs: "size-3.5",
  sm: "size-4",
  md: "size-5",
  lg: "size-6",
} as const

/**
 * 智能体头像：预设 key 渲染图标集矢量图标；其他非空字符串按彩色 emoji 渲染；空则默认机器人图标。
 */
export function AgentAvatar({
  icon,
  size = "sm",
  className,
}: {
  icon?: string | null
  size?: keyof typeof BOX_SIZE
  className?: string
}) {
  const value = icon?.trim() ?? ""
  const presetSvg = isAvatarPresetIcon(value) ? PRESET_SVG[value] : undefined
  return (
    <span
      aria-hidden="true"
      className={cn(
        "inline-flex shrink-0 select-none items-center justify-center overflow-hidden border border-border/50 bg-muted/60 text-foreground",
        BOX_SIZE[size],
        className
      )}
    >
      {presetSvg ? (
        <Icon icon={presetSvg as never} width={SVG_PX[size]} height={SVG_PX[size]} />
      ) : value ? (
        <span className="leading-none" style={{ fontFamily: EMOJI_FONT_FAMILY }}>{value}</span>
      ) : (
        <BotIcon className={cn(BOT_SIZE[size], "text-muted-foreground")} />
      )}
    </span>
  )
}