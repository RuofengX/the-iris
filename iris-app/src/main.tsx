import { StrictMode } from "react"
import { createRoot } from "react-dom/client"

import "./fonts.css"
import "./index.css"
import "./skins/lumen.css"
import "./chrome-polish.css"
import "./markdown-polish.css"
import "./skins/lumon-flat.css"
import "./skins/lumon-palettes.css"
import App from "./App"
import { WindowFrame } from "./components/window-frame"
import { SystemContextMenu } from "./components/system-context-menu"
import { initTheme, toggleThemeMode } from "./lib/theme"
import { initLumon } from "./lib/lumon"

// 启用 Lumon 扁平皮肤引擎：桌面端自动跟随已保存方案（每 2 秒同步），预览工坊按 URL/点选切换。
initLumon()

// 主题：默认跟随系统，手动切换后记住选择（dark / light 类供 shadcn dark: 变体使用）。
initTheme()
window.addEventListener("iris:ctx-toggle-theme", () => toggleThemeMode())

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <SystemContextMenu>
      <WindowFrame>
        <App />
      </WindowFrame>
    </SystemContextMenu>
  </StrictMode>
)
