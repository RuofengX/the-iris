import { StrictMode } from "react"
import { createRoot } from "react-dom/client"

import "./index.css"
import App from "./App"

// 主题跟随系统：给 <html> 打上 dark / light 类，供 shadcn 的 dark: 变体使用。
const media = window.matchMedia("(prefers-color-scheme: dark)")
function applyTheme() {
  document.documentElement.classList.toggle("dark", media.matches)
  document.documentElement.classList.toggle("light", !media.matches)
}
applyTheme()
media.addEventListener("change", applyTheme)

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App />
  </StrictMode>
)
