// MingCute 线性（-line）圆润图标统一封装：基于官方 @iconify/react 本地内联渲染，不走外网。
// 导出与原 Lucide 同名组件，保持调用处 className / size / strokeWidth 兼容。
import type { CSSProperties } from "react"
import { Icon } from "@iconify/react"
import iconDataMap from "@/lib/icon-data.json"

type IconBody = { body: string; width: number; height: number }
const DATA = iconDataMap as Record<string, IconBody>

export type IconProps = {
  className?: string
  style?: CSSProperties
  size?: number | string
  width?: number | string
  height?: number | string
  /** 兼容旧调用传入的描边宽度参数（MingCute -line 为填充路径型线宽，此处不另描边）。 */
  strokeWidth?: number | string
}

function createSolidIcon(exportName: string) {
  const data = DATA[exportName]
  function MingCuteLineIcon({ className, style, size, width, height }: IconProps) {
    return (
      <Icon
        icon={data as never}
        width={size ?? width ?? 24}
        height={size ?? height ?? 24}
        className={className}
        style={style}
      />
    )
  }
  MingCuteLineIcon.displayName = `MingCuteLine_${exportName}`
  return MingCuteLineIcon
}

export const AlertTriangleIcon = createSolidIcon("AlertTriangleIcon")
export const ArchiveIcon = createSolidIcon("ArchiveIcon")
export const UnarchiveIcon = createSolidIcon("UnarchiveIcon")
export const ArrowDownIcon = createSolidIcon("ArrowDownIcon")
export const ArrowRightIcon = createSolidIcon("ArrowRightIcon")
export const BlocksIcon = createSolidIcon("BlocksIcon")
export const BrainIcon = createSolidIcon("BrainIcon")
export const CheckIcon = createSolidIcon("CheckIcon")
export const ChevronDownIcon = createSolidIcon("ChevronDownIcon")
export const ChevronLeftIcon = createSolidIcon("ChevronLeftIcon")
export const ChevronRightIcon = createSolidIcon("ChevronRightIcon")
export const ChevronUpIcon = createSolidIcon("ChevronUpIcon")
export const CircleIcon = createSolidIcon("CircleIcon")
export const ClockIcon = createSolidIcon("ClockIcon")
export const CopyIcon = createSolidIcon("CopyIcon")
export const CornerDownLeftIcon = createSolidIcon("CornerDownLeftIcon")
export const DownloadIcon = createSolidIcon("DownloadIcon")
export const ExternalLinkIcon = createSolidIcon("ExternalLinkIcon")
export const Grid2X2Icon = createSolidIcon("Grid2X2Icon")
export const ImageIcon = createSolidIcon("ImageIcon")
export const LinkIcon = createSolidIcon("LinkIcon")
export const Loader2Icon = createSolidIcon("Loader2Icon")
export const LoaderCircleIcon = createSolidIcon("LoaderCircleIcon")
export const LockIcon = createSolidIcon("LockIcon")
export const Monitor = createSolidIcon("Monitor")
export const MonitorIcon = createSolidIcon("MonitorIcon")
export const MoonIcon = createSolidIcon("MoonIcon")
export const PanelLeft = createSolidIcon("PanelLeft")
export const PlusIcon = createSolidIcon("PlusIcon")
export const RefreshCwIcon = createSolidIcon("RefreshCwIcon")
export const RouterIcon = createSolidIcon("RouterIcon")
export const SearchIcon = createSolidIcon("SearchIcon")
export const ShieldAlertIcon = createSolidIcon("ShieldAlertIcon")
export const ShieldCheckIcon = createSolidIcon("ShieldCheckIcon")
export const SlidersHorizontalIcon = createSolidIcon("SlidersHorizontalIcon")
export const SquareIcon = createSolidIcon("SquareIcon")
export const SquareTerminalIcon = createSolidIcon("SquareTerminalIcon")
export const SunIcon = createSolidIcon("SunIcon")
export const Trash2Icon = createSolidIcon("Trash2Icon")
export const UnlinkIcon = createSolidIcon("UnlinkIcon")
export const WindowCloseIcon = createSolidIcon("WindowCloseIcon")
export const WindowMaxIcon = createSolidIcon("WindowMaxIcon")
export const WindowMinIcon = createSolidIcon("WindowMinIcon")
export const XIcon = createSolidIcon("XIcon")

export const CloudIcon = createSolidIcon("CloudIcon")
export const CloudRainIcon = createSolidIcon("CloudRainIcon")

export const BotIcon = createSolidIcon("BotIcon")

export const ChatIcon = createSolidIcon("ChatIcon")
export const ChartIcon = createSolidIcon("ChartIcon")
export const ArrowUpIcon = createSolidIcon("ArrowUpIcon")
export const LaptopIcon = createSolidIcon("LaptopIcon")
export const NetworkIcon = createSolidIcon("NetworkIcon")
export const MoreIcon = createSolidIcon("MoreIcon")
