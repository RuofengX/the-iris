import assert from "node:assert/strict"
import test from "node:test"
import {
  buildCardSrcDoc,
  decideGenerativeRender,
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
})
