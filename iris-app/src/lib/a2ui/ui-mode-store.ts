// 界面主题（一级 mode / 二级 style）轻量共享状态（React useSyncExternalStore，无额外依赖）。
// 供 App、设置弹窗、顶栏与会话内联卡片跨组件读取；网络请求与落盘由后端 `/api/ui/*` 负责。

import { useSyncExternalStore } from "react"
import { setUiExperimental as putUiExperimental, setUiMode as putUiMode, setUiStyle as putUiStyle } from "./api"
import type { A2uiStyle, UiMode } from "./types"

export type UiModeState = {
  mode: UiMode
  style: A2uiStyle
  /** 实验性功能开关：开启后设置中才展示界面主题（A2UI）切换区域。 */
  experimental: boolean
  /** 是否已从服务端快照初始化过（未初始化前按默认预设紧凑渲染，避免闪烁改动布局）。 */
  hydrated: boolean
}

let current: UiModeState = {
  mode: "preset_compact",
  style: "iris",
  experimental: false,
  hydrated: false,
}

const listeners = new Set<() => void>()

function emit(next: UiModeState) {
  if (
    current.mode === next.mode &&
    current.style === next.style &&
    current.experimental === next.experimental &&
    current.hydrated === next.hydrated
  ) {
    return
  }
  current = next
  for (const fn of listeners) fn()
}

function subscribe(fn: () => void): () => void {
  listeners.add(fn)
  return () => listeners.delete(fn)
}

function getSnapshot(): UiModeState {
  return current
}

/** 从服务端 `/api/state`、SSE `hello`/`mode`/`ui_style`/`ui_experimental` 或保存结果同步到本地状态。 */
export function syncUiStateFromServer(partial: {
  mode?: UiMode
  style?: A2uiStyle
  experimental?: boolean
}): void {
  emit({
    mode: partial.mode ?? current.mode,
    style: partial.style ?? current.style,
    experimental: partial.experimental ?? current.experimental,
    hydrated: true,
  })
}

/** 切换一级界面主题：先落库成功再更新本地（SSE 会同步其他窗口）。 */
export async function changeUiMode(mode: UiMode): Promise<UiMode> {
  const result = await putUiMode(mode)
  syncUiStateFromServer({ mode: result.mode })
  return result.mode
}

/** 切换二级 A2UI 风格：落库成功后更新本地（组件区通过监听 style 自动换肤）。 */
export async function changeUiStyle(style: A2uiStyle): Promise<A2uiStyle> {
  const result = await putUiStyle(style)
  syncUiStateFromServer({ style: result.style })
  return result.style
}

/** 切换实验性功能开关：落盘成功后更新共享状态（SSE 同步其他窗口）。 */
export async function changeUiExperimental(experimental: boolean): Promise<boolean> {
  const result = await putUiExperimental(experimental)
  syncUiStateFromServer({ experimental: result.experimental })
  return result.experimental
}

/** React Hook：返回 `{ mode, style, hydrated }`，随切换实时重渲染。 */
export function useUiMode(): UiModeState {
  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot)
}
