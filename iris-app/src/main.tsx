import { StrictMode } from "react"
import { createRoot } from "react-dom/client"

import "./index.css"
import "./skins/lumen.css"
import "./chrome-polish.css"
import "./markdown-polish.css"
import App from "./App"
import { initTheme } from "./lib/theme"

// 正式启用 Lumen 新 UI 皮肤（主推配方：soft 材质 / press 手感 / film LED 柔光灯膜 / calm 圆角）。
const rootEl = document.documentElement
rootEl.dataset.skin = "lumen"
rootEl.dataset.mat = "soft"
rootEl.dataset.key = "press"
rootEl.dataset.led = "film"
rootEl.dataset.rad = "calm"

// 主题：默认跟随系统，手动切换后记住选择（dark / light 类供 shadcn dark: 变体使用）。
initTheme()

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App />
  </StrictMode>
)
