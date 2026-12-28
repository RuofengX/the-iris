// 桌面壳（Tauri 2）的窗口控制。浏览器里打开同一页面时全部退化成空操作，
// 所以界面不需要知道自己在哪儿跑。

import { isTauri } from "@tauri-apps/api/core"
import { getCurrentWindow } from "@tauri-apps/api/window"

/** 当前窗口是否在 Tauri 桌面壳里（决定要不要画拖拽区与窗口按钮）。 */
export function inDesktop(): boolean {
  return isTauri()
}

/** 是否 macOS：桌面壳里在自绘顶栏左上角画红黄绿窗口灯，不自绘右上角按钮。 */
export function isMac(): boolean {
  return typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.platform)
}

/** 桌面壳里需要自绘右上角窗口按钮（Linux / Windows 不使用原生标题栏与边框）。 */
export function drawsWindowControls(): boolean {
  return inDesktop() && !isMac()
}

/** 桌面壳里是否在自绘顶栏左上角画 macOS 红黄绿按钮（边框与按钮都自己画，不用原生窗框）。 */
export function drawsMacTrafficLights(): boolean {
  return inDesktop() && isMac()
}

export type WindowResizeDirection =
  | "North"
  | "South"
  | "East"
  | "West"
  | "NorthEast"
  | "NorthWest"
  | "SouthEast"
  | "SouthWest"

/** 把鼠标按下当作「拖窗口」。 */
export function startWindowDrag(): void {
  if (!inDesktop()) {
    return
  }
  void getCurrentWindow().startDragging()
}

/** 最小化。 */
export function minimizeWindow(): void {
  if (!inDesktop()) {
    return
  }
  void getCurrentWindow().minimize()
}

/** 最大化 / 还原。 */
export function toggleMaximizeWindow(): void {
  if (!inDesktop()) {
    return
  }
  void getCurrentWindow().toggleMaximize()
}

/** 关闭窗口（桌面壳会把宿主一起停掉）。 */
export function closeWindow(): void {
  if (!inDesktop()) {
    return
  }
  void getCurrentWindow().close()
}

/** 从指定边或角开始拖拽调整窗口大小（无原生边框时由自绘边缘触发）。 */
export function startWindowResize(direction: WindowResizeDirection): void {
  if (!inDesktop()) {
    return
  }
  void getCurrentWindow().startResizeDragging(direction)
}

/** macOS 自绘绿灯：切换全屏。 */
export function toggleWindowFullscreen(): void {
  if (!inDesktop()) {
    return
  }
  const win = getCurrentWindow()
  void win.isFullscreen().then((full) => win.setFullscreen(!full))
}

/** 设置当前窗口标题（桌面壳里调用 Tauri setTitle，权限缺失或浏览器环境静默降级）。 */
export function setWindowTitle(title: string): void {
  const next = title.trim()
  if (!next) return
  if (typeof document !== "undefined") {
    document.title = next
  }
  if (!inDesktop()) {
    return
  }
  try {
    void getCurrentWindow()
      .setTitle(next)
      .catch(() => {})
  } catch {
    // 权限未授予或窗口已关闭：不影响界面。
  }
}

/** 查询窗口当前是否处于最大化或全屏（此时去掉自绘圆角与外框线）。 */
export async function isWindowMaximizedOrFullscreen(): Promise<boolean> {
  if (!inDesktop()) {
    return false
  }
  const win = getCurrentWindow()
  const [maximized, fullscreen] = await Promise.all([
    win.isMaximized().catch(() => false),
    win.isFullscreen().catch(() => false),
  ])
  return maximized || fullscreen
}
