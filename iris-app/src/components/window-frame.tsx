import { useEffect, useState, type ReactNode } from "react"
import { getCurrentWindow } from "@tauri-apps/api/window"
import {
  inDesktop,
  isWindowMaximizedOrFullscreen,
  startWindowResize,
  type WindowResizeDirection,
} from "@/lib/desktop"

const HANDLES: Array<{
  dir: WindowResizeDirection
  style: React.CSSProperties
  cursor: string
}> = [
  { dir: "North", style: { top: 0, left: 10, right: 10, height: 4 }, cursor: "ns-resize" },
  { dir: "South", style: { bottom: 0, left: 10, right: 10, height: 4 }, cursor: "ns-resize" },
  { dir: "West", style: { left: 0, top: 10, bottom: 10, width: 4 }, cursor: "ew-resize" },
  { dir: "East", style: { right: 0, top: 10, bottom: 10, width: 4 }, cursor: "ew-resize" },
  { dir: "NorthWest", style: { top: 0, left: 0, width: 10, height: 10 }, cursor: "nwse-resize" },
  { dir: "NorthEast", style: { top: 0, right: 0, width: 10, height: 10 }, cursor: "nesw-resize" },
  { dir: "SouthWest", style: { bottom: 0, left: 0, width: 10, height: 10 }, cursor: "nesw-resize" },
  { dir: "SouthEast", style: { bottom: 0, right: 0, width: 10, height: 10 }, cursor: "nwse-resize" },
]

/**
 * 自绘窗体外壳的状态与边缘拖拽：
 * - 桌面壳窗口本身 transparent + decorations(false)，不画任何原生边框；
 * - 外框 1px 线与圆角画在 `.iris-shell` 上（CSS 按 html[data-desktop-window] 生效）；
 * - 最大化或全屏时去掉圆角与外框线、隐藏拖拽边，避免边缘露缝。
 */
export function WindowFrame({ children }: { children: ReactNode }) {
  const desktop = inDesktop()
  const [unbordered, setUnbordered] = useState(false)

  useEffect(() => {
    if (!desktop) return
    const root = document.documentElement
    root.dataset.desktopWindow = "1"
    let disposed = false
    const sync = async () => {
      const next = await isWindowMaximizedOrFullscreen()
      if (disposed) return
      setUnbordered(next)
      root.dataset.windowUnbordered = next ? "1" : "0"
    }
    void sync()
    const win = getCurrentWindow()
    let unlisten: (() => void) | undefined
    void win.onResized(() => void sync()).then((fn) => {
      if (disposed) fn()
      else unlisten = fn
    })
    return () => {
      disposed = true
      unlisten?.()
      delete root.dataset.desktopWindow
      delete root.dataset.windowUnbordered
    }
  }, [desktop])

  if (!desktop) return <>{children}</>

  return (
    <>
      {children}
      {!unbordered && (
        <div aria-hidden="true" className="pointer-events-none fixed inset-0 z-40">
          {HANDLES.map((h) => (
            <div
              className="pointer-events-auto absolute"
              key={h.dir}
              onMouseDown={(event) => {
                if (event.button !== 0) return
                event.preventDefault()
                startWindowResize(h.dir)
              }}
              style={{ ...h.style, cursor: h.cursor }}
            />
          ))}
        </div>
      )}
    </>
  )
}