// 桌面壳（Tauri 2）的窗口控制。浏览器里打开同一页面时全部退化成空操作，
// 所以界面不需要知道自己在哪儿跑。

import { isTauri } from "@tauri-apps/api/core"
import { getCurrentWindow } from "@tauri-apps/api/window"

/** 当前窗口是否在 Tauri 桌面壳里（决定要不要画拖拽区与窗口按钮）。 */
export function inDesktop(): boolean {
  return isTauri()
}

/** 是否 macOS：保留系统红绿灯，不自绘窗口按钮。 */
export function isMac(): boolean {
  return typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.platform)
}

/** 桌面壳里需要自绘窗口按钮（Linux / Windows 去掉原生标题栏）。 */
export function drawsWindowControls(): boolean {
  return inDesktop() && !isMac()
}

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
