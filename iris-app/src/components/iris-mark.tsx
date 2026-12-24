// Iris 品牌标记「智瞳」：单色双圆环与中心圆点（与 iris-mark.svg 原版一致）。
// 外环 50% 透明度 + 实色内环 + 中心实心圆点；颜色走 currentColor，由主题变量与外层 className 决定。

type IrisMarkProps = {
  className?: string
  /** 装饰性默认为 true：品牌名由相邻文字承担时，读屏不该重复念一遍。 */
  label?: string
}

export function IrisMark({ className, label }: IrisMarkProps) {
  return (
    <svg
      aria-hidden={label ? undefined : true}
      aria-label={label}
      className={className}
      fill="none"
      role={label ? "img" : undefined}
      viewBox="0 0 64 64"
    >
      <g stroke="currentColor" fill="none">
        <circle cx="32" cy="32" r="26" strokeOpacity={0.5} strokeWidth={3} />
        <circle cx="32" cy="32" r="16" strokeWidth={3} />
      </g>
      <circle cx="32" cy="32" r="6" fill="currentColor" />
    </svg>
  )
}
