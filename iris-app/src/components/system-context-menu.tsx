// 整个系统统一右键菜单：替换 WebView 默认网页右键，按右键位置提供会话、链接、输入框与通用操作。
// 所有窗口（主窗口与副窗口）通过 main.tsx 挂载生效；底层复用 Radix ContextMenu。

import { useCallback, useRef, useState, type ReactNode } from "react"
import {
  ContextMenu,
  ContextMenuContent,
  ContextMenuItem,
  ContextMenuSeparator,
  ContextMenuShortcut,
  ContextMenuTrigger,
} from "@/components/ui/context-menu"

type MenuContext =
  | { kind: "link"; href: string; text: string }
  | { kind: "input"; element: HTMLInputElement | HTMLTextAreaElement }
  | {
      kind: "conversation"
      conversationId: string
      contextId: string
      agentRef: string
      archived: boolean
      title: string
    }
  | { kind: "general"; hasSelection: boolean }

function copyText(text: string) {
  if (!text) return
  void navigator.clipboard?.writeText(text).catch(() => {
    try {
      document.execCommand("copy")
    } catch {
      // 忽略剪贴板权限失败
    }
  })
}

/** 向受控 input/textarea 写入粘贴文本并触发原生 input 事件让 React 更新状态。 */
function insertTextIntoInput(el: HTMLInputElement | HTMLTextAreaElement, insert: string) {
  const proto = el instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype
  const setter = Object.getOwnPropertyDescriptor(proto, "value")?.set
  const start = el.selectionStart ?? el.value.length
  const end = el.selectionEnd ?? el.value.length
  const next = el.value.slice(0, start) + insert + el.value.slice(end)
  if (setter) setter.call(el, next)
  else el.value = next
  el.dispatchEvent(new Event("input", { bubbles: true }))
  const cursor = start + insert.length
  el.setSelectionRange(cursor, cursor)
}

async function pasteInto(el: HTMLInputElement | HTMLTextAreaElement) {
  try {
    const text = await navigator.clipboard.readText()
    if (text) {
      insertTextIntoInput(el, text)
      return
    }
  } catch {
    // 剪贴板读取被拒绝时退回 execCommand
  }
  try {
    document.execCommand("paste")
  } catch {
    // 忽略
  }
}

export function SystemContextMenu({ children }: { children: ReactNode }) {
  const [ctx, setCtx] = useState<MenuContext>({ kind: "general", hasSelection: false })
  const lastTargetRef = useRef<HTMLElement | null>(null)

  const handleContextMenuCapture = useCallback((event: React.MouseEvent) => {
    const target = event.target as HTMLElement | null
    lastTargetRef.current = target
    if (!target) return

    const convEl = target.closest<HTMLElement>("[data-ctx-conversation-id], [data-ctx-context-id]")
    if (convEl) {
      setCtx({
        kind: "conversation",
        conversationId: convEl.dataset.ctxConversationId ?? "",
        contextId: convEl.dataset.ctxContextId ?? "",
        agentRef: convEl.dataset.ctxAgentRef ?? "",
        archived: convEl.dataset.ctxArchived === "1",
        title: convEl.dataset.ctxTitle ?? "",
      })
      return
    }
    const inputEl = target.closest<HTMLInputElement | HTMLTextAreaElement>("input, textarea")
    if (inputEl) {
      setCtx({ kind: "input", element: inputEl })
      return
    }
    const linkEl = target.closest<HTMLAnchorElement>("a[href]")
    if (linkEl?.href) {
      setCtx({ kind: "link", href: linkEl.href, text: linkEl.textContent ?? "" })
      return
    }
    const selected = (window.getSelection()?.toString() ?? "").trim()
    setCtx({ kind: "general", hasSelection: selected.length > 0 })
  }, [])

  return (
    <ContextMenu>
      <ContextMenuTrigger asChild>
        <div className="contents" onContextMenuCapture={handleContextMenuCapture}>
          {children}
        </div>
      </ContextMenuTrigger>
      <ContextMenuContent className="w-48">
        {ctx.kind === "link" ? (
          <>
            <ContextMenuItem
              onSelect={() => {
                window.open(ctx.href, "_blank", "noopener,noreferrer")
              }}
            >
              在浏览器打开
            </ContextMenuItem>
            <ContextMenuItem onSelect={() => copyText(ctx.href)}>复制链接地址</ContextMenuItem>
            {ctx.text.trim() && (
              <ContextMenuItem onSelect={() => copyText(ctx.text.trim())}>复制链接文字</ContextMenuItem>
            )}
          </>
        ) : ctx.kind === "input" ? (
          <>
            <ContextMenuItem
              onSelect={() => {
                try {
                  document.execCommand("cut")
                } catch {}
              }}
            >
              剪切 <ContextMenuShortcut>Ctrl+X</ContextMenuShortcut>
            </ContextMenuItem>
            <ContextMenuItem
              onSelect={() => {
                const el = ctx.element
                const text = el.value.slice(el.selectionStart ?? 0, el.selectionEnd ?? 0)
                if (text) copyText(text)
              }}
            >
              复制 <ContextMenuShortcut>Ctrl+C</ContextMenuShortcut>
            </ContextMenuItem>
            <ContextMenuItem onSelect={() => void pasteInto(ctx.element)}>
              粘贴 <ContextMenuShortcut>Ctrl+V</ContextMenuShortcut>
            </ContextMenuItem>
            <ContextMenuSeparator />
            <ContextMenuItem
              onSelect={() => {
                ctx.element.focus()
                ctx.element.select()
              }}
            >
              全选 <ContextMenuShortcut>Ctrl+A</ContextMenuShortcut>
            </ContextMenuItem>
          </>
        ) : ctx.kind === "conversation" ? (
          <>
            {ctx.conversationId && (
              <ContextMenuItem
                onSelect={() => {
                  window.dispatchEvent(
                    new CustomEvent("iris:ctx-open-conversation", {
                      detail: { conversationId: ctx.conversationId },
                    })
                  )
                }}
              >
                打开会话
              </ContextMenuItem>
            )}
            {ctx.contextId && (
              <ContextMenuItem
                onSelect={() => {
                  window.dispatchEvent(
                    new CustomEvent("iris:ctx-open-conversation-window", {
                      detail: { agentRef: ctx.agentRef || "local:iris", contextId: ctx.contextId },
                    })
                  )
                }}
              >
                新窗口打开
              </ContextMenuItem>
            )}
            {ctx.conversationId && (
              <>
                <ContextMenuSeparator />
                <ContextMenuItem
                  onSelect={() => {
                    window.dispatchEvent(
                      new CustomEvent("iris:ctx-set-archived", {
                        detail: { conversationId: ctx.conversationId, archived: !ctx.archived },
                      })
                    )
                  }}
                >
                  {ctx.archived ? "取消归档" : "归档会话"}
                </ContextMenuItem>
              </>
            )}
            <ContextMenuSeparator />
            <ContextMenuItem onSelect={() => copyText(ctx.title)}>复制会话标题</ContextMenuItem>
            {ctx.contextId && (
              <ContextMenuItem onSelect={() => copyText(ctx.contextId)}>复制上下文 ID</ContextMenuItem>
            )}
          </>
        ) : (
          <>
            {ctx.hasSelection && (
              <>
                <ContextMenuItem onSelect={() => copyText(window.getSelection()?.toString() ?? "")}>
                  复制 <ContextMenuShortcut>Ctrl+C</ContextMenuShortcut>
                </ContextMenuItem>
                <ContextMenuSeparator />
              </>
            )}
            <ContextMenuItem
              onSelect={() => {
                try {
                  document.execCommand("selectAll")
                } catch {}
              }}
            >
              全选 <ContextMenuShortcut>Ctrl+A</ContextMenuShortcut>
            </ContextMenuItem>
            <ContextMenuSeparator />
            <ContextMenuItem
              onSelect={() => {
                window.dispatchEvent(new CustomEvent("iris:ctx-toggle-theme"))
              }}
            >
              切换深浅色模式
            </ContextMenuItem>
            <ContextMenuItem onSelect={() => window.location.reload()}>
              重新加载窗口
            </ContextMenuItem>
          </>
        )}
      </ContextMenuContent>
    </ContextMenu>
  )
}
