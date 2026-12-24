import { StrictMode } from "react"
import { createRoot } from "react-dom/client"

import "./index.css"
import "./skins/lumen.css"
import App from "./App"
import { initTheme } from "./lib/theme"

// 正式启用 Lumen 新 UI 皮肤（主推默认配方：soft 材质 / press 手感 / dot 灯珠 / calm 圆角）。
const rootEl = document.documentElement
rootEl.dataset.skin = "lumen"
rootEl.dataset.mat = "soft"
rootEl.dataset.key = "press"
rootEl.dataset.led = "dot"
rootEl.dataset.rad = "calm"

// 主题：默认跟随系统，手动切换后记住选择（dark / light 类供 shadcn dark: 变体使用）。
initTheme()

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App />
  </StrictMode>
)
