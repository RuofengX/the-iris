// 焦点灯膜与背景波点：纯 rAF 逐帧渲染，内层导光与外圈柔雾各做一次离屏模糊贴图；
// 背景点亮层预画成静态图层用 CSS opacity 交叉淡化，交接不闪烁且静止后停帧。
import { GLOW_CONFIG as cfg, type GlowConfig } from "@/lib/glow-config"
import { useEffect, useRef, useState, type RefObject } from "react"

type RGB = [number, number, number]
const TAU = Math.PI * 2
const LIVE_PAD = 72
const SLOT_COUNT = 5

const clamp = (v: number, a: number, b: number) => Math.max(a, Math.min(b, v))
function hexToRgb(hex: string): RGB {
  const n = Number.parseInt(hex.slice(1), 16)
  return [(n >> 16) & 255, (n >> 8) & 255, n & 255]
}
/** 单色明暗：向白或黑线性插值，不改变色相。 */
function shadeMono(hex: string, delta: number): RGB {
  const rgb = hexToRgb(hex)
  const t = clamp(Math.abs(delta) * 1.6, 0, 1)
  const target = delta >= 0 ? 255 : 0
  return [0, 1, 2].map((i) => Math.round(rgb[i] + (target - rgb[i]) * t)) as RGB
}
const rgba = (c: RGB, a: number) => `rgba(${c[0]},${c[1]},${c[2]},${a})`

function useDarkTheme(): boolean {
  const [dark, setDark] = useState(() => typeof document !== "undefined" && document.documentElement.classList.contains("dark"))
  useEffect(() => {
    const root = document.documentElement
    const update = () => {
      const isDark = root.classList.contains("dark")
      root.style.setProperty("--glow-a", isDark ? cfg.darkColor : cfg.lightColor)
      root.style.setProperty("--glow-b", isDark ? cfg.darkColor : cfg.lightColor)
      setDark(isDark)
    }
    update()
    const obs = new MutationObserver(update)
    obs.observe(root, { attributes: true, attributeFilter: ["class"] })
    return () => obs.disconnect()
  }, [])
  return dark
}

function roundedRectPath(ctx: CanvasRenderingContext2D, w: number, h: number, r: number) {
  const rr = Math.max(0, Math.min(r, w / 2, h / 2))
  ctx.beginPath()
  ctx.moveTo(rr, 0)
  ctx.arcTo(w, 0, w, h, rr)
  ctx.arcTo(w, h, 0, h, rr)
  ctx.arcTo(0, h, 0, 0, rr)
  ctx.arcTo(0, 0, w, 0, rr)
  ctx.closePath()
}

let scratchCanvas: HTMLCanvasElement | null = null
function drawBlurred(ctx: CanvasRenderingContext2D, w: number, h: number, lineWidth: number, color: RGB, alpha: number, blur: number, r: number, dpr: number) {
  const cw = w + LIVE_PAD * 2, ch = h + LIVE_PAD * 2
  if (!scratchCanvas) scratchCanvas = document.createElement("canvas")
  if (scratchCanvas.width !== Math.round(cw * dpr) || scratchCanvas.height !== Math.round(ch * dpr)) {
    scratchCanvas.width = Math.round(cw * dpr)
    scratchCanvas.height = Math.round(ch * dpr)
  }
  const s = scratchCanvas.getContext("2d")!
  s.setTransform(dpr, 0, 0, dpr, 0, 0)
  s.clearRect(0, 0, cw, ch)
  s.translate(LIVE_PAD, LIVE_PAD)
  s.lineWidth = lineWidth
  s.strokeStyle = rgba(color, alpha)
  roundedRectPath(s, w, h, r)
  s.stroke()
  ctx.save()
  ctx.filter = `blur(${blur}px)`
  ctx.drawImage(scratchCanvas, -LIVE_PAD, -LIVE_PAD, cw, ch)
  ctx.restore()
}

function drawGlowFrame(ctx: CanvasRenderingContext2D, w: number, h: number, t: number, light: boolean, c: GlowConfig, r: number) {
  const cw = w + LIVE_PAD * 2, ch = h + LIVE_PAD * 2
  const dpr = ctx.getTransform().a || 1
  const base = hexToRgb(light ? c.lightColor : c.darkColor)
  const breath = 1 - c.breatheAmount + c.breatheAmount * Math.sin(t * 0.85)
  ctx.save()
  ctx.filter = "none"
  ctx.clearRect(0, 0, cw, ch)
  ctx.translate(LIVE_PAD, LIVE_PAD)

  if (c.outerEnabled && c.outerOpacity > 0.01) {
    drawBlurred(ctx, w, h, c.outerWidth, light ? shadeMono(light ? c.lightColor : c.darkColor, -0.12) : base, c.outerOpacity * (light ? 0.2 : 0.45) * breath, c.outerBlur, r, dpr)
  }

  ctx.save()
  roundedRectPath(ctx, w, h, r)
  ctx.clip()
  ctx.globalCompositeOperation = light ? "multiply" : "source-over"
  if (c.innerEnabled && c.innerOpacity > 0.01) {
    drawBlurred(ctx, w, h, c.innerWidth, shadeMono(light ? c.lightColor : c.darkColor, -0.08), c.innerOpacity * (light ? 0.4 : 0.7) * breath, c.innerBlur, r, dpr)
  }
  ctx.globalCompositeOperation = "source-over"
  if (c.edgeLineEnabled && c.edgeLineOpacity > 0.01) {
    ctx.strokeStyle = rgba(shadeMono(light ? c.lightColor : c.darkColor, light ? -0.16 : 0.26), clamp(c.edgeLineOpacity * (0.85 + 0.15 * breath), 0, 1))
    ctx.lineWidth = 1.1
    ctx.translate(0.6, 0.6)
    roundedRectPath(ctx, w - 1.2, h - 1.2, Math.max(0, r - 0.6))
    ctx.stroke()
  }
  ctx.restore()
  ctx.restore()
}

export function ToolFocusGlow({ active }: { active: boolean }) {
  const canvasRef = useRef<HTMLCanvasElement>(null)
  const activeRef = useRef(active)
  activeRef.current = active
  const dark = useDarkTheme()
  const darkRef = useRef(dark)
  darkRef.current = dark
  const startRef = useRef<() => void>(() => {})

  useEffect(() => {
    const canvas = canvasRef.current
    const card = canvas?.parentElement?.parentElement
    const ctx = canvas?.getContext("2d")
    if (!canvas || !card || !ctx) return
    let w = 0, h = 0, dpr = 1, r = 6
    let raf: number | null = null
    let stopTimer: ReturnType<typeof setTimeout> | null = null
    let lastNow = performance.now(), simTime = 2.4, visible = true, disposed = false
    const reduced = window.matchMedia?.("(prefers-reduced-motion: reduce)").matches ?? false

    const drawNow = () => {
      if (!w || !h) return
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0)
      drawGlowFrame(ctx, w, h, simTime, !darkRef.current, cfg, r)
    }
    const rebuild = () => {
      const rect = card.getBoundingClientRect()
      if (!rect.width || !rect.height) return
      w = rect.width; h = rect.height
      r = parseFloat(getComputedStyle(card).borderRadius) || 0
      dpr = Math.min(window.devicePixelRatio || 1, 1.5)
      canvas.width = Math.round((w + LIVE_PAD * 2) * dpr)
      canvas.height = Math.round((h + LIVE_PAD * 2) * dpr)
    }
    const tick = (now: number) => {
      raf = null
      if (disposed || !visible || document.hidden) return
      const dt = Math.min(64, Math.max(1, now - lastNow))
      lastNow = now
      simTime += (dt / 1000) * cfg.flowSpeed
      drawNow()
      if (activeRef.current && !reduced) raf = requestAnimationFrame(tick)
    }
    startRef.current = () => {
      if (disposed || document.hidden) return
      if (stopTimer !== null) { clearTimeout(stopTimer); stopTimer = null }
      lastNow = performance.now()
      if (activeRef.current) {
        if (raf === null && !reduced) raf = requestAnimationFrame(tick)
        else drawNow()
      } else {
        drawNow()
        if (stopTimer !== null) clearTimeout(stopTimer)
        stopTimer = setTimeout(() => { if (!activeRef.current && raf !== null) { cancelAnimationFrame(raf); raf = null } }, 260)
      }
    }
    rebuild(); drawNow(); startRef.current()

    const ro = new ResizeObserver(() => { rebuild(); drawNow() })
    ro.observe(card)
    const io = new IntersectionObserver((entries) => {
      visible = entries[0]?.isIntersecting ?? true
      if (visible) startRef.current()
    })
    io.observe(card)
    const onVis = () => { if (!document.hidden) startRef.current() }
    document.addEventListener("visibilitychange", onVis)
    return () => {
      disposed = true
      if (raf !== null) cancelAnimationFrame(raf)
      if (stopTimer !== null) clearTimeout(stopTimer)
      ro.disconnect(); io.disconnect()
      document.removeEventListener("visibilitychange", onVis)
    }
  }, [dark])

  useEffect(() => { startRef.current() }, [active])
  return <div className="term-glow-live" data-active={active} aria-hidden="true"><canvas ref={canvasRef} /></div>
}

type Slot = { canvas: HTMLCanvasElement; owner: Element | null; active: boolean; usedAt: number }

export function AmbientDotField({ containerRef }: { containerRef: RefObject<HTMLDivElement | null> }) {
  const baseRef = useRef<HTMLCanvasElement>(null)
  const slotRefs = useRef<(HTMLCanvasElement | null)[]>([])
  const dark = useDarkTheme()

  useEffect(() => {
    const base = baseRef.current, container = containerRef.current
    const bctx = base?.getContext("2d")
    if (!base || !container || !bctx) return
    const slots: Slot[] = slotRefs.current.slice(0, SLOT_COUNT).filter((c): c is HTMLCanvasElement => Boolean(c)).map((canvas) => ({ canvas, owner: null, active: false, usedAt: 0 }))
    const template = document.createElement("canvas")
    const dpr = Math.min(window.devicePixelRatio || 1, 1.5)
    const light = !dark

    const applyMask = (canvas: HTMLCanvasElement, rect: DOMRect) => {
      const scale = cfg.bgGlowRadius / 200, origin = base.getBoundingClientRect()
      const vars: Record<string, number> = {
        "--mx": rect.x - origin.left + rect.width / 2,
        "--my": rect.y - origin.top + rect.height / 2,
        "--mw": rect.width * 0.52 * scale + 120 * scale,
        "--mh": rect.height * 0.5 + 170 * scale,
      }
      for (const [k, v] of Object.entries(vars)) canvas.style.setProperty(k, `${Math.round(v)}px`)
    }

    const rebuild = () => {
      const rect = container.getBoundingClientRect()
      if (!rect.width || !rect.height) return
      const w = rect.width, h = rect.height, cw = Math.round(w * dpr), ch = Math.round(h * dpr)
      base.width = template.width = cw
      base.height = template.height = ch
      bctx.setTransform(dpr, 0, 0, dpr, 0, 0)
      bctx.clearRect(0, 0, w, h)
      if (cfg.bgDotsEnabled) {
        bctx.fillStyle = light ? `rgba(100,116,145,${0.24 * cfg.bgDotsOpacity})` : `rgba(148,163,196,${0.12 * cfg.bgDotsOpacity})`
        for (let y = 14; y < h; y += 20) for (let x = 14; x < w; x += 20) bctx.fillRect(x - 1, y - 1, 2, 2)
      }
      const lctx = template.getContext("2d")
      if (lctx) {
        lctx.setTransform(dpr, 0, 0, dpr, 0, 0)
        lctx.clearRect(0, 0, w, h)
        lctx.fillStyle = rgba(shadeMono(light ? cfg.lightColor : cfg.darkColor, 0), clamp(0.85 * cfg.bgGlowStrength, 0, 1))
        lctx.beginPath()
        for (let y = 14; y < h; y += 20) for (let x = 14; x < w; x += 20) { lctx.moveTo(x + 1.7, y); lctx.arc(x, y, 1.7, 0, TAU) }
        lctx.fill()
      }
      for (const s of slots) {
        const ctx = s.canvas.getContext("2d")
        s.canvas.width = cw; s.canvas.height = ch
        ctx?.clearRect(0, 0, cw, ch)
        ctx?.drawImage(template, 0, 0)
        if (s.owner?.isConnected) applyMask(s.canvas, s.owner.getBoundingClientRect())
      }
    }

    const sync = () => {
      const activeEls = cfg.bgGlowEnabled ? Array.from(container.querySelectorAll('[data-focus-active="true"]')) : []
      const activeSet = new Set<Element>(activeEls)
      for (const s of slots) {
        if (s.active && (!s.owner || !activeSet.has(s.owner))) { s.active = false; s.owner = null; s.canvas.style.opacity = "0" }
      }
      for (const el of activeEls) {
        if (slots.some((s) => s.active && s.owner === el)) continue
        const s = slots.find((x) => !x.active && (x.owner === null || parseFloat(getComputedStyle(x.canvas).opacity) < 0.02))
          ?? [...slots].sort((a, b) => a.usedAt - b.usedAt)[0]
        if (!s) continue
        applyMask(s.canvas, el.getBoundingClientRect())
        s.canvas.style.transition = "none"
        s.canvas.style.opacity = String(parseFloat(getComputedStyle(s.canvas).opacity) || 0)
        void s.canvas.offsetWidth
        s.canvas.style.transition = ""
        s.canvas.style.opacity = "1"
        s.active = true; s.owner = el; s.usedAt = performance.now()
      }
    }

    rebuild(); sync()
    const ro = new ResizeObserver(() => { rebuild(); sync() })
    ro.observe(container)
    const mo = new MutationObserver(sync)
    mo.observe(container, { childList: true, subtree: true, attributes: true, attributeFilter: ["data-focus-active"] })
    return () => { ro.disconnect(); mo.disconnect() }
  }, [containerRef, dark])

  return (
    <div aria-hidden="true" className="pointer-events-none absolute inset-0 z-0 overflow-hidden">
      <canvas ref={baseRef} className="absolute inset-0 h-full w-full" />
      {Array.from({ length: SLOT_COUNT }, (_, i) => (
        <canvas key={i} ref={(el) => { slotRefs.current[i] = el }} className="ambient-lit-canvas absolute inset-0 h-full w-full opacity-0" />
      ))}
    </div>
  )
}
