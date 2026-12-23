import { StrictMode } from "react"
import { createRoot } from "react-dom/client"

import "./index.css"
import App from "./App"
import { initTheme } from "./lib/theme"

// 主题：默认跟随系统，手动切换后记住选择（dark / light 类供 shadcn dark: 变体使用）。
initTheme()

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App />
  </StrictMode>
)
