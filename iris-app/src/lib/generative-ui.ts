// 生成式 UI 纯逻辑：AI 自写卡片（render_ui）的工具名解析、输出校验与沙箱 HTML 文档拼装。
// 不依赖 DOM/React，可直接用 node --test 跑单元测试。兼容 AI SDK 的 `tool-renderUi` 命名。

export type GenerativePartInput = {
  type: string
  name?: string
  state: string
  input?: unknown
  output?: unknown
}

export type UiCardDoc = {
  title: string
  html: string
}

export type GenerativeRenderDecision =
  | { mode: "loading" }
  | { mode: "card"; doc: UiCardDoc }
  | { mode: "fallback" }

/** `render_ui` html 上限：与契约 12.1.9 一致的 200KB UTF-8 字节（不是 JS 字符数）。 */
export const MAX_CARD_HTML_BYTES = 200 * 1024
export const MAX_CARD_AGENT_REF_LENGTH = 200

const utf8Encoder = new TextEncoder()

export function isCardHtmlSizeAllowed(html: string): boolean {
  return utf8Encoder.encode(html).byteLength <= MAX_CARD_HTML_BYTES
}

/** 宿主 <html> 上需要同步进沙箱卡片的属性名：class 或任意 data-*。 */
export function isThemeAttributeName(name: string | null | undefined): boolean {
  return typeof name === "string" && (name === "class" || name.startsWith("data-"))
}

export type CardIncomingMessage =
  | { kind: "height"; height: number }
  | { kind: "send_message"; text: string }
  | { kind: "switch_agent"; agent_ref: string }

/**
 * 沙箱 iframe postMessage 白名单解析：只放行高度上报、发送文本与切换本地 agent。
 * 宿主侧仍需核对 event.source 为当前卡片 iframe 自身窗口。
 */
export function parseCardIncomingMessage(data: unknown): CardIncomingMessage | null {
  if (!data || typeof data !== "object" || Array.isArray(data)) return null
  const record = data as Record<string, unknown>
  if (record.type === "iris:ui-height") {
    return typeof record.height === "number" && Number.isFinite(record.height)
      ? { kind: "height", height: record.height }
      : null
  }
  if (record.type === "iris:ui-send") {
    if (typeof record.text !== "string") return null
    const text = record.text.trim()
    return text && text.length <= 4000 ? { kind: "send_message", text } : null
  }
  if (record.type === "iris:ui-switch-agent") {
    if (typeof record.agent_ref !== "string") return null
    const agentRef = record.agent_ref.trim()
    if (!agentRef || agentRef.length > MAX_CARD_AGENT_REF_LENGTH) return null
    return { kind: "switch_agent", agent_ref: agentRef }
  }
  return null
}

function camelToSnake(value: string): string {
  return value
    .replace(/([a-z0-9])([A-Z])/g, "$1_$2")
    .toLowerCase()
    .replace(/-/g, "_")
}

/** 解析工具名：`part.type === "tool"` 用 `name`；`"tool-xxx"` 去前缀并转 snake_case。 */
export function resolveGenerativeToolName(part: Pick<GenerativePartInput, "type" | "name">): string {
  let raw = ""
  if (part.type === "tool") {
    raw = part.name ?? ""
  } else if (part.type.startsWith("tool-")) {
    raw = part.type.slice("tool-".length)
  }
  const norm = camelToSnake(raw.trim())
  if (norm === "render_card") return "render_ui"
  return norm
}

/** 从工具输出（对象、JSON 字符串或 {data: ...} 包装）中提取 AI 写的卡片 HTML。 */
export function parseUiCardDoc(raw: unknown): UiCardDoc | null {
  let value = raw
  if (typeof value === "string") {
    const trimmed = value.trim()
    if (trimmed.startsWith("<")) {
      return isCardHtmlSizeAllowed(trimmed) ? { title: "", html: trimmed } : null
    }
    try {
      value = JSON.parse(trimmed)
    } catch {
      return null
    }
  }
  if (value && typeof value === "object" && !Array.isArray(value)) {
    const obj = value as Record<string, unknown>
    if (typeof obj.html !== "string" && obj.data && typeof obj.data === "object") {
      return parseUiCardDoc(obj.data)
    }
    const html = typeof obj.html === "string" ? obj.html : ""
    if (!html.trim() || !isCardHtmlSizeAllowed(html)) return null
    const title = typeof obj.title === "string" ? obj.title.trim().slice(0, 80) : ""
    return { title, html }
  }
  return null
}

/**
 * 决定工具 part 的渲染形态：未决审批和异常一律回退标准工具/审批卡（绝不吞审批、不崩页）。
 */
export function decideGenerativeRender(part: GenerativePartInput): GenerativeRenderDecision {
  const toolName = resolveGenerativeToolName(part)
  if (toolName !== "render_ui") return { mode: "fallback" }
  if (part.state === "input-streaming" || part.state === "input-available") {
    return { mode: "loading" }
  }
  if (part.state !== "output-available") return { mode: "fallback" }
  const doc = parseUiCardDoc(part.output)
  return doc ? { mode: "card", doc } : { mode: "fallback" }
}

/** 清洗注入 iframe 样式表的主题变量值，防止闭合 </style>。 */
function safeCssValue(raw: string): string {
  const trimmed = raw.trim()
  if (!trimmed || /[<>]/.test(trimmed) || trimmed.includes("url(")) return ""
  return trimmed.slice(0, 120)
}

// 卡片使用宿主同一套透光底色、边缘高光和按钮层级。
const BASE_CARD_CSS = `
*, *::before, *::after { box-sizing: border-box; }
:root { color-scheme: var(--card-scheme, light); }
html, body { margin: 0; padding: 0; background: transparent; color: var(--foreground, #152136); font-family: "PingFang SC", "Noto Sans SC", "Noto Sans CJK SC", "Microsoft YaHei", system-ui, "Apple Color Emoji", "Segoe UI Emoji", "Noto Color Emoji", sans-serif; font-size: 12px; line-height: 1.55; -webkit-font-smoothing: antialiased; }
body { padding: 6px 0; display: flow-root; overflow-wrap: anywhere; }
h1, h2, h3, h4 { margin: 0 0 5px; font-weight: 600; line-height: 1.35; color: var(--foreground, #152136); }
h1 { font-size: 16px; } h2 { font-size: 13px; } h3, h4 { font-size: 12px; }
p { margin: 0 0 6px; } p:last-child { margin-bottom: 0; }
ul, ol { margin: 0 0 6px; padding-left: 16px; } li { margin: 2px 0; }
hr { border: 0; border-top: 1px solid var(--border, #cad6e7); margin: 8px 0; }
code, pre, .mono { font-family: "Geist Mono", ui-monospace, SFMono-Regular, monospace; font-size: 11.5px; }
pre { margin: 6px 0; padding: 8px 10px; border-radius: 8px; background: var(--muted, #ebf1fa); overflow-x: auto; }
table { width: 100%; border-collapse: collapse; font-size: 12px; margin: 6px 0; }
th, td { text-align: left; padding: 5px 8px; border-bottom: 1px solid var(--border, #cad6e7); }
th { font-weight: 500; color: var(--muted-foreground, #53647c); font-size: 11px; }
.row { display: flex; align-items: center; gap: 10px; min-width: 0; }
.col { display: flex; flex-direction: column; gap: 5px; min-width: 0; }
.between { justify-content: space-between; }
.wrap { flex-wrap: wrap; }
.grow { flex: 1 1 0%; min-width: 0; }
.muted { color: var(--muted-foreground, #53647c); }
.small { font-size: 12px; }
.tiny { font-size: 11px; }
.mono { font-family: "Geist Mono", ui-monospace, monospace; }
.card, .box, .metric { box-shadow: inset 0 1px var(--highlight, rgba(255,255,255,0.5)); }
.card, .box { background: var(--card); border: 1px solid var(--border, #cad6e7); border-radius: var(--radius, 6px); padding: 10px 12px; }
.glow { background: var(--accent); border-color: transparent; }
.grid { display: grid; gap: 10px; }
.grid-2 { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 10px; }
.grid-3 { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 10px; }
.metric { display: flex; flex-direction: column; gap: 2px; padding: 10px 12px; border-radius: var(--radius, 6px); background: var(--muted, #ebf1fa); border: 1px solid var(--border, #cad6e7); }
.metric b, .metric .value { font-size: 20px; line-height: 1.2; font-weight: 600; letter-spacing: -0.01em; }
.badge { display: inline-flex; align-items: center; height: 20px; padding: 0 6px; border-radius: 5px; font-size: 11px; line-height: 1; border: 1px solid var(--border, #cad6e7); color: var(--muted-foreground, #53647c); background: transparent; white-space: nowrap; }
.badge-blue, .badge.primary { color: var(--primary); background: color-mix(in srgb, var(--primary) 10%, transparent); border-color: color-mix(in srgb, var(--primary) 22%, transparent); }
.badge-green { color: #4a6e5d; border-color: rgba(74,110,93,.22); background: rgba(74,110,93,.08); }
.badge-amber { color: #7d6440; border-color: rgba(125,100,64,.24); background: rgba(125,100,64,.08); }
.btn { display: inline-flex; align-items: center; justify-content: center; gap: 5px; height: 28px; padding: 0 10px; border-radius: var(--control-radius, 4px); font-size: 12px; font-family: inherit; cursor: pointer; border: 1px solid var(--border, #cad6e7); background: var(--card, #fff); color: var(--foreground, #152136); transition: background-color .15s, border-color .15s, color .15s; }
.btn:hover { background: var(--muted, #ebf1fa); }
.btn-primary, .btn.primary { background-color: #2d3c4a; background-image: linear-gradient(180deg, #364757, #293743); color: #f4f7fa; border-color: transparent; box-shadow: inset 0 1px 0 rgba(255,255,255,.22), 0 2px 8px rgba(30,45,60,.16); }
.btn-primary:hover, .btn.primary:hover { background-color: #35485a; background-image: linear-gradient(180deg, #3f5366, #2e3f4e); color: #ffffff; }
.kv { display: grid; grid-template-columns: max-content 1fr; gap: 4px 10px; font-size: 12px; }
.kv > :nth-child(odd) { color: var(--muted-foreground, #53647c); }
.bar { height: 4px; border-radius: 99px; background: var(--muted, #cad6e7); overflow: hidden; }
.bar > i { display: block; height: 100%; border-radius: inherit; background: var(--primary); }
input, select, textarea { font: inherit; font-size: 12px; color: var(--foreground); background: var(--card); border: 1px solid var(--border); border-radius: var(--control-radius, 4px); padding: 4px 8px; outline: none; }
:is(button, a, input, textarea):focus-visible { outline: 2px solid color-mix(in srgb, var(--primary) 45%, transparent); outline-offset: 1px; }
@media (max-width: 380px) { .grid-3 { grid-template-columns: 1fr; } .row { flex-wrap: wrap; } }
@media (prefers-reduced-motion: reduce) { .btn { transition: none; } }
input:focus, textarea:focus { border-color: color-mix(in srgb, var(--primary) 45%, var(--border)); }
`

export const BRIDGE_SCRIPT = `
(function () {
  function applyVars(vars) {
    if (!vars || typeof vars !== 'object') return;
    var root = document.documentElement;
    for (var k in vars) {
      if (Object.prototype.hasOwnProperty.call(vars, k) && typeof vars[k] === 'string' && k.indexOf('--') === 0) {
        root.style.setProperty(k, vars[k]);
      }
    }
  }
  Object.defineProperty(window, 'irisCard', {
    value: Object.freeze({
      send: function (text) {
        if (typeof text !== 'string') return;
        var clean = text.trim().slice(0, 4000);
        if (clean) parent.postMessage({ type: 'iris:ui-send', text: clean }, '*');
      },
      switchAgent: function (agentRef) {
        if (typeof agentRef !== 'string') return;
        var clean = agentRef.trim().slice(0, 200);
        if (clean) parent.postMessage({ type: 'iris:ui-switch-agent', agent_ref: clean }, '*');
      }
    }),
    writable: false,
    configurable: false
  });
  window.addEventListener('message', function (ev) {
    var d = ev.data;
    if (d && d.type === 'iris:ui-theme' && d.vars) applyVars(d.vars);
  });
  function reportHeight() {
    var h = 0;
    if (document.body) {
      var r = document.body.getBoundingClientRect();
      h = Math.max(r.height, document.body.scrollHeight);
    }
    if (!h && document.documentElement) h = document.documentElement.scrollHeight;
    parent.postMessage({ type: 'iris:ui-height', height: Math.ceil(h) }, '*');
  }
  window.addEventListener('DOMContentLoaded', function () {
    reportHeight();
    if (typeof ResizeObserver !== 'undefined') {
      var ro = new ResizeObserver(reportHeight);
      ro.observe(document.body || document.documentElement);
    }
  });
  window.addEventListener('load', reportHeight);
})();
`

/** 拼装沙箱 iframe 的完整 srcDoc：严格 CSP 禁外联，预置 Iris 原生变量与样式，模型 HTML 只在 body 内渲染。 */
export function buildCardSrcDoc(
  doc: UiCardDoc,
  vars: Record<string, string>,
  scheme: "light" | "dark" = "light"
): string {
  const varLines = Object.entries(vars)
    .map(([k, v]) => {
      if (!k.startsWith("--")) return ""
      const clean = safeCssValue(v)
      return clean ? `${k}: ${clean};` : ""
    })
    .filter(Boolean)
    .join(" ")
  const csp =
    "default-src 'none'; connect-src 'none'; img-src data: blob:; style-src 'unsafe-inline'; script-src 'unsafe-inline'; font-src data:; media-src data: blob:; frame-src 'none'; child-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'"
  return (
    `<!doctype html><html lang="zh-CN"><head><meta charset="utf-8">` +
    `<meta http-equiv="Content-Security-Policy" content="${csp}">` +
    `<style>:root { ${varLines} --card-scheme: ${scheme}; }${BASE_CARD_CSS}</style>` +
    `<script>${BRIDGE_SCRIPT}</script>` +
    `</head><body>${doc.html}</body></html>`
  )
}
