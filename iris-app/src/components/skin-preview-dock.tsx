// Lumon 外观方案工坊：在浏览器里实时点选方案、微调四个细节，并一键应用到桌面窗口。
// 仅在 URL 带 ?studio=1（或用户点顶栏外观按钮打开）时显示，正式桌面默认隐藏。

import { useCallback, useEffect, useState } from "react"

import {
  applyLumon,
  configFromSearch,
  LUMON_DIMENSIONS,
  LUMON_PRESETS,
  saveServerLumon,
  type LumonConfig,
} from "@/lib/lumon"
import { applyThemeMode, type ThemeMode } from "@/lib/theme"
import { CheckIcon, CopyIcon, SunIcon, MoonIcon } from "@/components/icons"

function currentDark(): boolean {
  if (typeof document === "undefined") return false
  return document.documentElement.classList.contains("dark")
}

export function SkinPreviewDock() {
  const [open, setOpen] = useState(
    () => new URLSearchParams(window.location.search).get("studio") === "1",
  )
  const [config, setConfig] = useState<LumonConfig>(() => readInitialConfig())
  const [dark, setDark] = useState(currentDark)
  const [savedState, setSavedState] = useState<"idle" | "saving" | "done" | "error">("idle")
  const [copied, setCopied] = useState(false)

  const update = useCallback((next: LumonConfig) => {
    setConfig(next)
    applyLumon(next)
    setSavedState("idle")
    const url = new URL(window.location.href)
    url.searchParams.set("studio", "1")
    url.searchParams.delete("preset")
    for (const [k, v] of Object.entries(next)) if (v) url.searchParams.set(k, v)
    url.searchParams.set("dark", document.documentElement.classList.contains("dark") ? "1" : "0")
    window.history.replaceState(null, "", url)
  }, [])

  useEffect(() => {
    const handler = () => setOpen(true)
    window.addEventListener("iris-open-skin-studio", handler)
    return () => window.removeEventListener("iris-open-skin-studio", handler)
  }, [])

  if (!open) return null

  const applyPreset = (id: string) => {
    const preset = LUMON_PRESETS.find((p) => p.id === id)
    if (preset) update({ ...preset.config })
  }

  const toggleDark = () => {
    const next: ThemeMode = dark ? "light" : "dark"
    setDark(!dark)
    applyThemeMode(next)
    try { window.localStorage.setItem("iris-theme-mode", next) } catch { /* ignore */ }
    update({ ...config, theme: next })
  }

  const handleSaveToDesktop = async () => {
    setSavedState("saving")
    try {
      await saveServerLumon({ ...config, theme: currentDark() ? "dark" : "light" })
      setSavedState("done")
      window.setTimeout(() => setSavedState("idle"), 3000)
    } catch {
      setSavedState("error")
    }
  }

  const handleCopyLink = async () => {
    try {
      const url = new URL(window.location.href)
      url.searchParams.set("studio", "1")
      for (const [k, v] of Object.entries(config)) url.searchParams.set(k, v)
      await navigator.clipboard.writeText(url.toString())
      setCopied(true)
      window.setTimeout(() => setCopied(false), 1800)
    } catch { /* ignore */ }
  }

  return (
    <div className="relative z-30 shrink-0 border-b border-border bg-card px-4 py-2.5 text-foreground">
      <div className="mb-2 flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-baseline gap-2.5">
          <span className="text-xs font-semibold tracking-tight">Lumon 扁平 · 外观方案</span>
          <span className="text-caption text-muted-foreground">点方案实时预览，可单独微调细节；点「应用到桌面」桌面窗口 2 秒内自动换肤</span>
        </div>
        <div className="flex items-center gap-1.5">
          <button
            type="button"
            onClick={toggleDark}
            className="inline-flex h-7 items-center gap-1.5 rounded-md border border-border/70 bg-background px-2.5 text-xs text-foreground/85 transition-colors hover:bg-muted"
          >
            {dark ? <MoonIcon className="size-3.5" /> : <SunIcon className="size-3.5" />}
            {dark ? "暗色" : "亮色"}
          </button>
          <button
            type="button"
            onClick={() => void handleCopyLink()}
            className="inline-flex h-7 items-center gap-1.5 rounded-md border border-border/70 bg-background px-2.5 text-xs text-foreground/85 transition-colors hover:bg-muted"
          >
            {copied ? <CheckIcon className="size-3.5" /> : <CopyIcon className="size-3.5" />}
            {copied ? "已复制链接" : "复制链接"}
          </button>
          <button
            type="button"
            onClick={() => void handleSaveToDesktop()}
            disabled={savedState === "saving"}
            className="inline-flex h-7 items-center gap-1.5 rounded-md bg-primary px-3 text-xs font-medium text-primary-foreground transition-opacity hover:opacity-90 disabled:opacity-60"
          >
            {savedState === "saving"
              ? "应用中…"
              : savedState === "done"
                ? "已应用到桌面 ✓"
                : savedState === "error"
                  ? "保存失败，重试"
                  : "应用到桌面"}
          </button>
          <button
            type="button"
            aria-label="收起方案工坊"
            onClick={() => {
              setOpen(false)
              const url = new URL(window.location.href)
              url.searchParams.delete("studio")
              window.history.replaceState(null, "", url)
            }}
            className="inline-flex size-7 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-muted hover:text-foreground"
          >
            ×
          </button>
        </div>
      </div>

      <div className="grid grid-cols-2 gap-2 sm:grid-cols-4 xl:grid-cols-8">
        {LUMON_PRESETS.map((preset) => {
          const selected =
            config.palette === preset.config.palette &&
            config.mat === preset.config.mat &&
            config.key === preset.config.key &&
            config.led === preset.config.led &&
            config.rad === preset.config.rad
          const [bg, side, card, accent, line] = preset.swatch
          return (
            <button
              key={preset.id}
              type="button"
              onClick={() => applyPreset(preset.id)}
              className={`rounded-md border p-2 text-left transition-colors ${
                selected
                  ? "border-primary bg-accent/35 ring-1 ring-primary/25"
                  : "border-border/70 bg-background hover:border-border hover:bg-muted/35"
              }`}
            >
              <span
                className="mb-1.5 flex h-9 w-full overflow-hidden rounded-[4px] border"
                style={{ background: bg, borderColor: line }}
              >
                <span className="h-full w-[26%] shrink-0 border-r" style={{ background: side, borderColor: line }} />
                <span className="flex flex-1 flex-col justify-center gap-1 px-1.5">
                  <span className="h-1.5 w-[72%] rounded-full" style={{ background: accent, opacity: 0.85 }} />
                  <span className="h-2.5 w-full rounded-[2px] border" style={{ background: card, borderColor: line }} />
                </span>
              </span>
              <span className="block truncate text-xs font-medium leading-4 text-foreground">{preset.name}</span>
              <span className="mt-0.5 block truncate text-[10px] leading-4 text-muted-foreground">{preset.subtitle}</span>
            </button>
          )
        })}
      </div>

      <div className="mt-2.5 flex flex-wrap items-center gap-x-5 gap-y-1.5 border-t border-border/50 pt-2">
        {LUMON_DIMENSIONS.map((dim) => (
          <div key={dim.field} className="flex items-center gap-1.5">
            <span className="text-caption text-muted-foreground">{dim.label}</span>
            <div className="flex items-center gap-0.5 rounded-md bg-muted/45 p-0.5">
              {dim.options.map((opt) => {
                const active = config[dim.field] === opt.id
                return (
                  <button
                    key={opt.id}
                    type="button"
                    onClick={() => update({ ...config, [dim.field]: opt.id })}
                    className={`h-5.5 rounded-[4px] px-2 text-[11px] leading-none transition-colors ${
                      active ? "bg-background font-medium text-foreground shadow-none ring-1 ring-border/80" : "text-muted-foreground hover:text-foreground"
                    }`}
                  >
                    {opt.label}
                  </button>
                )
              })}
            </div>
          </div>
        ))}
      </div>
    </div>
  )
}

function readInitialConfig(): LumonConfig {
  return configFromSearch(currentFromDom())
}

function currentFromDom(): LumonConfig {
  const d = document.documentElement.dataset
  return {
    palette: d.palette || "lumen",
    mat: d.mat || "soft",
    key: d.key || "soft",
    led: d.led || "off",
    rad: d.rad || "calm",
  }
}
