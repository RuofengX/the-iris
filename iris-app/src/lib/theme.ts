// 深浅色主题：默认跟随系统；用户点顶栏切换按钮后记住手动选择（localStorage），下次启动保持。

export type ThemeMode = "light" | "dark"

const STORAGE_KEY = "iris-theme-mode"

export function readStoredTheme(): ThemeMode | null {
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY)
    return raw === "dark" || raw === "light" ? raw : null
  } catch {
    return null
  }
}

export function applyThemeMode(mode: ThemeMode): void {
  const root = document.documentElement
  root.classList.toggle("dark", mode === "dark")
  root.classList.toggle("light", mode === "light")
}

function systemTheme(media: MediaQueryList): ThemeMode {
  return media.matches ? "dark" : "light"
}

export function initTheme(): void {
  const media = window.matchMedia("(prefers-color-scheme: dark)")
  const stored = readStoredTheme()
  applyThemeMode(stored ?? systemTheme(media))
  media.addEventListener("change", (event) => {
    // 用户手动选过深浅色后不再被系统主题覆盖。
    if (!readStoredTheme()) {
      applyThemeMode(event.matches ? "dark" : "light")
    }
  })
  // 同源各窗口共享 localStorage：主窗口切换日夜模式时副窗口实时跟随（副窗口切换也会同步主窗口）。
  window.addEventListener("storage", (event) => {
    if (event.key === STORAGE_KEY || event.key === null) {
      applyThemeMode(readStoredTheme() ?? systemTheme(media))
    }
  })
}

export function toggleThemeMode(): ThemeMode {
  const isDark = document.documentElement.classList.contains("dark")
  const next: ThemeMode = isDark ? "light" : "dark"
  try {
    window.localStorage.setItem(STORAGE_KEY, next)
  } catch {
    // localStorage 不可用时仍然本次会话内生效。
  }
  applyThemeMode(next)
  return next
}
