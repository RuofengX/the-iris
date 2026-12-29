// 浏览器面板界面操作规则与真实分辨率视口计算（纯函数，可直接用 node --test 单测）。

export type BrowserInputState = "locked" | "unlocked" | string

export type BrowserViewportTarget = {
  /** 传给 CDP 的 CSS 逻辑宽度 */
  width: number
  /** 传给 CDP 的 CSS 逻辑高度 */
  height: number
  /** 传给 CDP 的 deviceScaleFactor（屏幕真实像素密度） */
  scaleFactor: number
  /** 最终物理渲染像素宽（width * scaleFactor） */
  physicalWidth: number
  /** 最终物理渲染像素高（height * scaleFactor） */
  physicalHeight: number
}

/** 只有解锁态（用户操作中）才允许切换标签、新建/关闭标签和使用地址栏。 */
export function canUseBrowserChrome(inputState: BrowserInputState): boolean {
  return inputState === "unlocked"
}

/** 归一化屏幕 DPR：非有限数或小于等于 0 回退 1，夹在 0.5..=4.0 并保留三位小数。 */
export function normalizeDeviceScaleFactor(raw: number): number {
  if (!Number.isFinite(raw) || raw <= 0) return 1
  const clamped = Math.min(4, Math.max(0.5, raw))
  return Math.round(clamped * 1000) / 1000
}

/**
 * 计算浏览器视口：CSS 尺寸贴合面板实际大小（或 16:9 内接框），像素密度取真实 DPR。
 * 填满窗口时 CSS 尺寸即窗口内容区尺寸、物理像素即真实屏幕像素，不再固定在小分辨率上拉伸。
 */
export function computeBrowserViewport(
  availWidth: number,
  availHeight: number,
  keepAspectRatio: boolean,
  devicePixelRatio: number
): BrowserViewportTarget {
  const w = Math.max(40, Math.floor(Number.isFinite(availWidth) ? availWidth : 40))
  const h = Math.max(40, Math.floor(Number.isFinite(availHeight) ? availHeight : 40))
  let width = w
  let height = h
  if (keepAspectRatio) {
    if (w / h > 16 / 9) {
      height = h
      width = Math.max(40, Math.round((h * 16) / 9))
    } else {
      width = w
      height = Math.max(40, Math.round((w * 9) / 16))
    }
  }
  const scaleFactor = normalizeDeviceScaleFactor(devicePixelRatio)
  return {
    width,
    height,
    scaleFactor,
    physicalWidth: Math.round(width * scaleFactor),
    physicalHeight: Math.round(height * scaleFactor),
  }
}
