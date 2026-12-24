import { useEffect, useState } from "react"

import { applyThemeMode } from "@/lib/theme"

type LegacySkin = "default" | "precision" | "swiss" | "editorial" | "terminal" | "spatial" | "console"

const LEGACY_OPTIONS: Array<{ id: LegacySkin; label: string }> = [
  { id: "default", label: "原版扁平风" },
  { id: "precision", label: "旧 1 · 精密仪器" },
  { id: "swiss", label: "旧 2 · 瑞士网格" },
  { id: "editorial", label: "旧 3 · 纸感杂志" },
  { id: "terminal", label: "旧 4 · 字符终端" },
  { id: "spatial", label: "旧 5 · 浮岛空间" },
  { id: "console", label: "旧 6 · 机械按键" },
]

type MatKey = "soft" | "pure" | "bevel"
type FeelKey = "press" | "soft" | "inset"
type LedKey = "dot" | "film" | "off"
type RadKey = "calm" | "tight" | "soft"

interface Recipe {
  mat: MatKey
  key: FeelKey
  led: LedKey
  rad: RadKey
}

const DEFAULT_RECIPE: Recipe = { mat: "soft", key: "press", led: "dot", rad: "calm" }

const GROUPS = [
  {
    label: "表面层次",
    field: "mat" as const,
    options: [
      { id: "soft", label: "温润分层" },
      { id: "pure", label: "纯净哑光" },
      { id: "bevel", label: "铝面倒角" },
    ],
  },
  {
    label: "按键手感",
    field: "key" as const,
    options: [
      { id: "press", label: "按压凹陷" },
      { id: "soft", label: "半平微凸" },
      { id: "inset", label: "内嵌键槽" },
    ],
  },
  {
    label: "LED 灯膜",
    field: "led" as const,
    options: [
      { id: "dot", label: "微光灯珠" },
      { id: "film", label: "接缝灯丝" },
      { id: "off", label: "极静无光" },
    ],
  },
  {
    label: "圆角尺度",
    field: "rad" as const,
    options: [
      { id: "calm", label: "舒展 8px" },
      { id: "tight", label: "收敛 5px" },
      { id: "soft", label: "圆润 12px" },
    ],
  },
] as const

const CACHE_BUST = "v7"
const cssCache = new Map<string, string>()

async function fetchSkinCss(id: string): Promise<string | null> {
  const key = `${id}:${CACHE_BUST}`
  if (cssCache.has(key)) return cssCache.get(key)!
  try {
    const res = await fetch(`/skins/${id}.css?v=${CACHE_BUST}`, { cache: "no-store" })
    if (!res.ok) return null
    const text = await res.text()
    const trimmed = text.trimStart().toLowerCase()
    if (!text.trim() || trimmed.startsWith("<!doctype") || trimmed.startsWith("<html")) {
      return null
    }
    cssCache.set(key, text)
    return text
  } catch {
    return null
  }
}

function readInitial() {
  const q = new URLSearchParams(window.location.search)
  const skinParam = q.get("skin")
  const isLegacy = LEGACY_OPTIONS.some((o) => o.id === skinParam) && skinParam !== null
  const skin: "lumen" | LegacySkin = isLegacy ? (skinParam as LegacySkin) : "lumen"
  const pick = <T extends string>(name: string, allowed: readonly T[], fallback: T): T => {
    const v = q.get(name) as T | null
    return v && (allowed as readonly string[]).includes(v) ? v : fallback
  }
  const recipe: Recipe = {
    mat: pick("mat", ["soft", "pure", "bevel"], DEFAULT_RECIPE.mat),
    key: pick("key", ["press", "soft", "inset"], DEFAULT_RECIPE.key),
    led: pick("led", ["dot", "film", "off"], DEFAULT_RECIPE.led),
    rad: pick("rad", ["calm", "tight", "soft"], DEFAULT_RECIPE.rad),
  }
  return { skin, recipe, dark: q.get("dark") === "1" || (q.get("dark") === null && window.localStorage.getItem("iris-theme-mode") === "dark") }
}

export function SkinPreviewDock() {
  const [initial] = useState(readInitial)
  const [mode, setMode] = useState<"lumen" | LegacySkin>(initial.skin)
  const [recipe, setRecipe] = useState<Recipe>(initial.recipe)
  const [dark, setDark] = useState(initial.dark)

  useEffect(() => {
    let active = true
    const html = document.documentElement

    if (mode === "default") {
      html.removeAttribute("data-skin")
      html.removeAttribute("data-mat")
      html.removeAttribute("data-key")
      html.removeAttribute("data-led")
      html.removeAttribute("data-rad")
      document.getElementById("skin-preview-style")?.remove()
    } else {
      const cssId = mode === "lumen" ? "lumen" : mode
      const apply = (css: string) => {
        if (!active) return
        let tag = document.getElementById("skin-preview-style") as HTMLStyleElement | null
        if (!tag) {
          tag = document.createElement("style")
          tag.id = "skin-preview-style"
          document.head.appendChild(tag)
        }
        tag.textContent = css
        html.dataset.skin = cssId
        if (mode === "lumen") {
          html.dataset.mat = recipe.mat
          html.dataset.key = recipe.key
          html.dataset.led = recipe.led
          html.dataset.rad = recipe.rad
        } else {
          html.removeAttribute("data-mat")
          html.removeAttribute("data-key")
          html.removeAttribute("data-led")
          html.removeAttribute("data-rad")
        }
      }
      if (cssCache.has(`${cssId}:${CACHE_BUST}`)) {
        apply(cssCache.get(`${cssId}:${CACHE_BUST}`)!)
      } else {
        void fetchSkinCss(cssId).then((css) => {
          if (css) apply(css)
        })
      }
    }

    const url = new URL(window.location.href)
    if (mode === "lumen") {
      url.searchParams.set("skin", "lumen")
      url.searchParams.set("mat", recipe.mat)
      url.searchParams.set("key", recipe.key)
      url.searchParams.set("led", recipe.led)
      url.searchParams.set("rad", recipe.rad)
    } else {
      url.searchParams.set("skin", mode)
      url.searchParams.delete("mat")
      url.searchParams.delete("key")
      url.searchParams.delete("led")
      url.searchParams.delete("rad")
    }
    if (dark) url.searchParams.set("dark", "1")
    else url.searchParams.delete("dark")
    window.history.replaceState(null, "", url)

    return () => {
      active = false
    }
  }, [mode, recipe, dark])

  useEffect(() => {
    const modeStr = dark ? "dark" : "light"
    window.localStorage.setItem("iris-theme-mode", modeStr)
    applyThemeMode(modeStr)
    const t = window.setTimeout(() => applyThemeMode(modeStr), 80)
    return () => window.clearTimeout(t)
  }, [dark])

  const updatePart = (field: keyof Recipe, value: string) => {
    setMode("lumen")
    setRecipe((prev) => ({ ...prev, [field]: value }))
  }

  return (
    <div id="skin-preview-dock" style={{ flexShrink: 0, position: "relative", zIndex: 60 }}>
      {/* 第一行：模式与工具 */}
      <div
        style={{
          display: "flex",
          alignItems: "center",
          gap: 10,
          padding: "4px 12px",
          background: "#191c22",
          color: "#e5e7eb",
          borderBottom: "1px solid #2c313b",
          fontFamily: '"Inter", "PingFang SC", system-ui, sans-serif',
          fontSize: 12,
        }}
      >
        <button
          type="button"
          onClick={() => setMode("lumen")}
          style={{
            cursor: "pointer",
            border: mode === "lumen" ? "1px solid #7d93ad" : "1px solid #3a414e",
            background: mode === "lumen" ? "#33475c" : "#252a33",
            color: "#eef3f8",
            borderRadius: 4,
            padding: "2px 9px",
            fontSize: 12,
            fontWeight: 600,
          }}
        >
          主推融合 · iOS6拟物 × LED灯膜 × 极简
        </button>

        <label style={{ display: "flex", alignItems: "center", gap: 6, color: "#9ca3af", fontSize: 11 }}>
          旧方案对照：
          <select
            value={mode === "lumen" ? "" : mode}
            onChange={(e) => {
              if (e.target.value) setMode(e.target.value as LegacySkin)
            }}
            style={{
              background: "#242830",
              color: "#d1d5db",
              border: "1px solid #383e4a",
              borderRadius: 4,
              padding: "2px 6px",
              fontSize: 11,
            }}
          >
            {mode === "lumen" && <option value="">（未选择）</option>}
            {LEGACY_OPTIONS.map((o) => (
              <option key={o.id} value={o.id}>
                {o.label}
              </option>
            ))}
          </select>
        </label>

        <button
          type="button"
          onClick={() => setDark((d) => !d)}
          style={{
            marginLeft: "auto",
            cursor: "pointer",
            border: "1px solid #4b5563",
            background: "#111318",
            color: "#e5e7eb",
            borderRadius: 4,
            padding: "2px 10px",
            fontSize: 11,
          }}
        >
          {dark ? "暗色中 · 切亮色" : "亮色中 · 切暗色"}
        </button>
      </div>

      {/* 第二行：4 组元素实时选择（只在主推融合方案下显示） */}
      {mode === "lumen" && (
        <div
          style={{
            display: "flex",
            alignItems: "center",
            flexWrap: "wrap",
            gap: "6px 18px",
            padding: "5px 14px",
            background: dark ? "#262a32" : "#f5f6f8",
            color: dark ? "#d1d5db" : "#3a4150",
            borderBottom: "1px solid rgba(80,95,120,0.14)",
            fontFamily: '"Inter", "PingFang SC", system-ui, sans-serif',
            fontSize: 11,
          }}
        >
          {GROUPS.map((g) => (
            <div key={g.field} style={{ display: "flex", alignItems: "center", gap: 6 }}>
              <span style={{ color: dark ? "#9ca3af" : "#6b7280", fontWeight: 500 }}>{g.label}</span>
              <div style={{ display: "flex", gap: 2, background: dark ? "#1b1e24" : "#e7eaef", padding: 2, borderRadius: 5 }}>
                {g.options.map((o) => {
                  const selected = recipe[g.field] === o.id
                  return (
                    <button
                      key={o.id}
                      type="button"
                      data-part-btn={`${g.field}-${o.id}`}
                      onClick={() => updatePart(g.field, o.id)}
                      style={{
                        cursor: "pointer",
                        border: "none",
                        background: selected ? (dark ? "#3b4759" : "#ffffff") : "transparent",
                        color: selected ? (dark ? "#ffffff" : "#243b53") : dark ? "#9ca3af" : "#5b6472",
                        boxShadow: selected ? "0 1px 2px rgba(0,0,0,0.12)" : "none",
                        borderRadius: 4,
                        padding: "2px 7px",
                        fontSize: 11,
                        fontWeight: selected ? 600 : 400,
                        lineHeight: 1.45,
                      }}
                    >
                      {o.label}
                    </button>
                  )
                })}
              </div>
            </div>
          ))}
          <span style={{ marginLeft: "auto", color: dark ? "#8b95a5" : "#8a93a3", fontSize: 10 }}>
            调好元素后，直接复制浏览器地址栏链接发我即可定稿
          </span>
        </div>
      )}
    </div>
  )
}
