// Lumon 扁平版方案与皮肤引擎：8 套预置方案 + 四个细节参数（表面/按键/灯膜/圆角）。
// 通过 <html> 的 data-* 属性驱动静态打包的 lumon-flat.css 与 lumon-palettes.css，切换零闪烁。

import { applyThemeMode, type ThemeMode } from "@/lib/theme"

export interface LumonConfig {
  palette: string
  mat: string
  key: string
  led: string
  rad: string
  /** 可选：随方案一起保存/同步的亮暗模式（保存到桌面时带上，应用时同步主题）。 */
  theme?: ThemeMode
}

export interface LumonPreset {
  id: string
  name: string
  subtitle: string
  config: LumonConfig
  // 缩略预览色：[主底色, 侧栏色, 卡片色, 强调色, 细线色]
  swatch: [string, string, string, string, string]
}

export const DEFAULT_LUMON: LumonConfig = {
  palette: "lumen",
  mat: "soft",
  key: "soft",
  led: "off",
  rad: "calm",
}

export const LUMON_PRESETS: LumonPreset[] = [
  {
    id: "classic",
    name: "经典 Lumon 扁平",
    subtitle: "柔雾灰蓝 · 纯平无灯",
    config: { palette: "lumen", mat: "soft", key: "soft", led: "off", rad: "calm" },
    swatch: ["#f4f6f8", "#e9edf1", "#ffffff", "#466886", "#dde2e8"],
  },
  {
    id: "alabaster",
    name: "极简净白细线",
    subtitle: "净白底 · 细线分明 · 利落小角",
    config: { palette: "alabaster", mat: "bevel", key: "inset", led: "off", rad: "tight" },
    swatch: ["#ffffff", "#f4f5f7", "#ffffff", "#2f4b6e", "#e2e6ec"],
  },
  {
    id: "mist-film",
    name: "雾蓝清透灯膜",
    subtitle: "浅雾蓝 · 底缘柔光灯膜",
    config: { palette: "mist-blue", mat: "soft", key: "soft", led: "film", rad: "calm" },
    swatch: ["#f2f6fa", "#e6eef6", "#ffffff", "#3a76b8", "#d8e4ef"],
  },
  {
    id: "graphite",
    name: "石墨冷峻深灰",
    subtitle: "深石墨层次 · 灯珠微光",
    config: { palette: "graphite", mat: "pure", key: "soft", led: "dot", rad: "tight" },
    swatch: ["#1f232b", "#181b21", "#2a2f3a", "#8fa8c8", "#353c49"],
  },
  {
    id: "nordic",
    name: "北欧冷青哑光",
    subtitle: "冷青色调 · 哑光纯净面",
    config: { palette: "nordic-teal", mat: "pure", key: "press", led: "off", rad: "calm" },
    swatch: ["#f3f8f7", "#e7f0ee", "#ffffff", "#2f7a72", "#d9e8e5"],
  },
  {
    id: "warm-stone",
    name: "暖岩米灰舒展",
    subtitle: "暖米纸感 · 细线框 · 大圆角",
    config: { palette: "warm-stone", mat: "bevel", key: "inset", led: "off", rad: "soft" },
    swatch: ["#f8f7f5", "#efede9", "#ffffff", "#8c5b3f", "#e4e1dc"],
  },
  {
    id: "mono",
    name: "黑白秩序细框",
    subtitle: "无彩色黑白 · 4px 利落线框",
    config: { palette: "mono", mat: "bevel", key: "inset", led: "off", rad: "tight" },
    swatch: ["#ffffff", "#f6f6f7", "#ffffff", "#18181b", "#e5e5e7"],
  },
  {
    id: "iris-film",
    name: "鸢尾紫柔光灯膜",
    subtitle: "淡鸢尾紫 · 接缝导光膜",
    config: { palette: "iris-violet", mat: "pure", key: "soft", led: "film", rad: "soft" },
    swatch: ["#f6f5fa", "#ecebf5", "#ffffff", "#5b5ea6", "#e0def0"],
  },
]

export const LUMON_DIMENSIONS = [
  {
    field: "palette" as const,
    label: "色调风格",
    options: [
      { id: "lumen", label: "灰蓝" },
      { id: "alabaster", label: "净白" },
      { id: "mist-blue", label: "雾蓝" },
      { id: "graphite", label: "石墨" },
      { id: "nordic-teal", label: "冷青" },
      { id: "warm-stone", label: "暖岩" },
      { id: "mono", label: "黑白" },
      { id: "iris-violet", label: "鸢尾紫" },
    ],
  },
  {
    field: "mat" as const,
    label: "表面层次",
    options: [
      { id: "pure", label: "纯净哑光" },
      { id: "soft", label: "温润分层" },
      { id: "bevel", label: "细线分明" },
    ],
  },
  {
    field: "key" as const,
    label: "按键手感",
    options: [
      { id: "soft", label: "纯平变色" },
      { id: "press", label: "轻触反馈" },
      { id: "inset", label: "细线框选" },
    ],
  },
  {
    field: "led" as const,
    label: "LED 灯膜",
    options: [
      { id: "off", label: "极静无光" },
      { id: "film", label: "柔光灯膜" },
      { id: "dot", label: "微光灯珠" },
    ],
  },
  {
    field: "rad" as const,
    label: "圆角尺度",
    options: [
      { id: "tight", label: "4px 利落" },
      { id: "calm", label: "6px 适中" },
      { id: "soft", label: "10px 舒展" },
    ],
  },
]

type DimKey = "palette" | "mat" | "key" | "led" | "rad"
const VALID: Record<DimKey, string[]> = {
  palette: LUMON_DIMENSIONS[0].options.map((o) => o.id),
  mat: LUMON_DIMENSIONS[1].options.map((o) => o.id),
  key: LUMON_DIMENSIONS[2].options.map((o) => o.id),
  led: LUMON_DIMENSIONS[3].options.map((o) => o.id),
  rad: LUMON_DIMENSIONS[4].options.map((o) => o.id),
}

/** 清洗外部 JSON 为合法配置（未知键回退默认）。 */
export function normalizeLumon(input: Partial<LumonConfig> | null | undefined): LumonConfig {
  const out = { ...DEFAULT_LUMON }
  if (input && typeof input === "object") {
    for (const key of ["palette", "mat", "key", "led", "rad"] as const) {
      const v = input[key]
      if (typeof v === "string" && VALID[key].includes(v)) out[key] = v
    }
    if (input.theme === "dark" || input.theme === "light") out.theme = input.theme
  }
  return out
}

/** 把 Lumon 扁平配置应用到根元素（幂等、零闪烁）。 */
export function applyLumon(cfg: LumonConfig): void {
  if (cfg.theme === "dark" || cfg.theme === "light") {
    applyThemeMode(cfg.theme)
    try { window.localStorage.setItem("iris-theme-mode", cfg.theme) } catch { /* ignore */ }
  }
  const root = document.documentElement
  root.dataset.uiSkin = "1"
  root.dataset.skin = "lumen"
  root.dataset.flat = "1"
  root.dataset.palette = cfg.palette
  root.dataset.mat = cfg.mat
  root.dataset.key = cfg.key
  root.dataset.led = cfg.led
  root.dataset.rad = cfg.rad
}

/** 读取当前根元素上的 Lumon 配置。 */
export function readCurrentLumon(): LumonConfig {
  const d = document.documentElement.dataset
  return normalizeLumon({
    palette: d.palette,
    mat: d.mat,
    key: d.key,
    led: d.led,
    rad: d.rad,
  })
}

/** 从 URL 查询参数覆盖配置（支持 ?palette=...&mat=... 或 ?preset=<方案id>）。 */
export function configFromSearch(cfg: LumonConfig): LumonConfig {
  const q = new URLSearchParams(window.location.search)
  let next = { ...cfg }
  const presetId = q.get("preset")
  if (presetId) {
    const found = LUMON_PRESETS.find((p) => p.id === presetId)
    if (found) next = { ...found.config }
  }
  const patch: Partial<LumonConfig> = {}
  for (const key of ["palette", "mat", "key", "led", "rad"] as const) {
    const v = q.get(key)
    if (v) patch[key] = v
  }
  next = normalizeLumon({ ...next, ...patch })
  const dark = q.get("dark")
  if (dark === "1" || dark === "0") {
    const mode: ThemeMode = dark === "1" ? "dark" : "light"
    next.theme = mode
  }
  if (next.theme) {
    applyThemeMode(next.theme)
    try { window.localStorage.setItem("iris-theme-mode", next.theme) } catch { /* ignore */ }
  }
  return next
}

export async function fetchServerLumon(): Promise<LumonConfig | null> {
  try {
    const res = await fetch("/api/ui-skin", { cache: "no-store" })
    if (!res.ok) return null
    return normalizeLumon(await res.json())
  } catch {
    return null
  }
}

export async function saveServerLumon(cfg: LumonConfig): Promise<void> {
  const res = await fetch("/api/ui-skin", {
    method: "PUT",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(cfg),
  })
  if (!res.ok) throw new Error(`保存失败（HTTP ${res.status}）`)
}

function sameConfig(a: LumonConfig, b: LumonConfig): boolean {
  return a.palette === b.palette && a.mat === b.mat && a.key === b.key && a.led === b.led && a.rad === b.rad
}

/**
 * 初始化 Lumon 引擎：
 * - 桌面正式窗口（非 studio 预览模式）：先读服务端保存的方案应用，并每 2 秒轮询一次同步「应用到桌面」的新选择；
 * - 预览工坊模式（URL 带 studio=1）：优先用 URL 参数/默认方案，不自动被服务端覆盖正在挑选的方案。
 */
export function initLumon(): void {
  const studio = new URLSearchParams(window.location.search).get("studio") === "1"
  applyLumon(DEFAULT_LUMON)
  if (studio) {
    applyLumon(configFromSearch(DEFAULT_LUMON))
    return
  }
  void fetchServerLumon().then((cfg) => {
    applyLumon(configFromSearch(cfg ?? DEFAULT_LUMON))
  })
  window.setInterval(() => {
    void fetchServerLumon().then((cfg) => {
      if (!cfg) return
      const cur = readCurrentLumon()
      if (!sameConfig(cur, cfg)) applyLumon(cfg)
    })
  }, 2000)
}
