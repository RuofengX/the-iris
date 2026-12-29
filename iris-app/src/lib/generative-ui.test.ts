import assert from "node:assert/strict"
import test from "node:test"
import {
  MAX_CARD_HTML_BYTES,
  buildCardSrcDoc,
  decideGenerativeRender,
  isCardHtmlSizeAllowed,
  isThemeAttributeName,
  parseCardIncomingMessage,
  parseUiCardDoc,
  resolveGenerativeToolName,
} from "./generative-ui.ts"

test("render_ui 工具名兼容 AI SDK camelCase 与下划线、别名 render_card", () => {
  assert.equal(resolveGenerativeToolName({ type: "tool-renderUi" }), "render_ui")
  assert.equal(resolveGenerativeToolName({ type: "tool-render_ui" }), "render_ui")
  assert.equal(resolveGenerativeToolName({ type: "tool", name: "render_ui" }), "render_ui")
  assert.equal(resolveGenerativeToolName({ type: "tool", name: "render_card" }), "render_ui")
  assert.equal(resolveGenerativeToolName({ type: "text" }), "")
})

test("AI 自写卡片两阶段：input-available 骨架，output-available 渲染 HTML 文档", () => {
  assert.deepEqual(
    decideGenerativeRender({ type: "tool-renderUi", state: "input-available" }),
    { mode: "loading" }
  )
  const d = decideGenerativeRender({
    type: "tool",
    name: "render_ui",
    state: "output-available",
    output: { title: "任务看板", html: "<div class='card'>你好</div>" },
  })
  assert.deepEqual(d, { mode: "card", doc: { title: "任务看板", html: "<div class='card'>你好</div>" } })
  assert.deepEqual(parseUiCardDoc('{"html":"<p>ok</p>"}'), { title: "", html: "<p>ok</p>" })
})

test("安全回退：未决审批不被生成卡吞掉，空 HTML/畸形输出回退普通工具卡", () => {
  const approval = decideGenerativeRender({
    type: "tool-renderUi",
    state: "approval-requested",
    output: { html: "<b>hi</b>" },
  })
  assert.deepEqual(approval, { mode: "fallback" })
  assert.equal(parseUiCardDoc({ html: "   " }), null)
  assert.equal(parseUiCardDoc({ nope: 1 }), null)
  assert.deepEqual(
    decideGenerativeRender({ type: "tool-renderUi", state: "output-error" }),
    { mode: "fallback" }
  )
})

test("沙箱 srcDoc：CSP 禁一切外联、带宿主主题变量与桥接，模型 HTML 不改写桥接脚本", () => {
  const html = buildCardSrcDoc(
    { title: "卡片", html: "<button onclick=\"irisCard.send('确认')\">确定</button>" },
    { "--foreground": "#111111", "--border": "#ddd", "--glow-a": "url(evil)" },
    "dark"
  )
  assert.ok(html.includes("connect-src 'none'"))
  assert.ok(html.includes("default-src 'none'"))
  assert.ok(html.includes("--foreground: #111111;"))
  assert.ok(!html.includes("url(evil)"), "恶意 CSS 值必须被剔除")
  assert.ok(html.indexOf("window, 'irisCard'") < html.indexOf("onclick=\"irisCard.send"), "桥接先于模型内容安装")
  assert.ok(html.includes("d.type === 'iris:ui-theme'"), "iframe 内保留主题变量监听")
  assert.ok(html.includes("switchAgent: function"), "桥接暴露 window.irisCard.switchAgent")
  assert.ok(html.includes("type: 'iris:ui-switch-agent'"), "switchAgent 发送白名单消息类型")
  assert.ok(html.indexOf("switchAgent: function") < html.indexOf("onclick=\"irisCard.send"), "switchAgent 同样先于模型 HTML 安装")
})

test("render_ui html 上限按 UTF-8 字节 200KB 判定，中文多字节不会少算", () => {
  assert.equal(MAX_CARD_HTML_BYTES, 200 * 1024)
  assert.equal(isCardHtmlSizeAllowed("a".repeat(204800)), true)
  assert.equal(isCardHtmlSizeAllowed("a".repeat(204801)), false)

  // 68266 个“中”(204798 字节) + "ab" = 恰好 204800 字节，但 JS length 远小于 204800。
  const exactCjk = "中".repeat(68266) + "ab"
  assert.ok(exactCjk.length < 100_000)
  assert.deepEqual(parseUiCardDoc({ html: exactCjk }), { title: "", html: exactCjk })
  assert.equal(parseUiCardDoc({ html: exactCjk + "c" }), null)
  assert.equal(parseUiCardDoc({ html: "中".repeat(70_000) }), null)

  const exactRaw = "<" + "中".repeat(68266) + "a"
  assert.ok(parseUiCardDoc(exactRaw), "字符串直传分支同样允许恰好 204800 字节")
  assert.equal(parseUiCardDoc(exactRaw + "a"), null, "字符串直传分支超 1 字节拒绝")
})

test("主题属性过滤同时覆盖 class 与 data-*，排除 style 等无关属性", () => {
  assert.equal(isThemeAttributeName("class"), true)
  assert.equal(isThemeAttributeName("data-theme"), true)
  assert.equal(isThemeAttributeName("data-lumon-color"), true)
  assert.equal(isThemeAttributeName("style"), false)
  assert.equal(isThemeAttributeName("id"), false)
  assert.equal(isThemeAttributeName("data"), false)
  assert.equal(isThemeAttributeName(null), false)
  assert.equal(isThemeAttributeName(undefined), false)
})

test("沙箱 postMessage 白名单解析：放行 switch-agent，拒绝非法 agent_ref 与未知类型", () => {
  assert.deepEqual(
    parseCardIncomingMessage({ type: "iris:ui-switch-agent", agent_ref: " local:iris " }),
    { kind: "switch_agent", agent_ref: "local:iris" }
  )
  assert.equal(parseCardIncomingMessage({ type: "iris:ui-switch-agent", agent_ref: "" }), null)
  assert.equal(parseCardIncomingMessage({ type: "iris:ui-switch-agent", agent_ref: "   " }), null)
  assert.equal(parseCardIncomingMessage({ type: "iris:ui-switch-agent", agent_ref: 42 }), null)
  assert.equal(parseCardIncomingMessage({ type: "iris:ui-switch-agent", agent_ref: null }), null)
  assert.equal(
    parseCardIncomingMessage({ type: "iris:ui-switch-agent", agent_ref: "a".repeat(201) }),
    null
  )
  assert.equal(parseCardIncomingMessage({ type: "iris:ui-switch-agent" }), null)

  assert.deepEqual(parseCardIncomingMessage({ type: "iris:ui-send", text: "  你好  " }), {
    kind: "send_message",
    text: "你好",
  })
  assert.equal(parseCardIncomingMessage({ type: "iris:ui-send", text: "  " }), null)
  assert.equal(parseCardIncomingMessage({ type: "iris:ui-send", text: "x".repeat(4001) }), null)
  assert.deepEqual(parseCardIncomingMessage({ type: "iris:ui-height", height: 120.5 }), {
    kind: "height",
    height: 120.5,
  })
  assert.equal(parseCardIncomingMessage({ type: "iris:ui-height", height: Number.NaN }), null)
  assert.equal(parseCardIncomingMessage({ type: "iris:ui-exec", script: "alert(1)" }), null)
  assert.equal(parseCardIncomingMessage(null), null)
  assert.equal(parseCardIncomingMessage("switch"), null)
})
