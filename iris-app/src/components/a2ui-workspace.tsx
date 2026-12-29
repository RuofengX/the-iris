// 主工作区 A2UI 挂载组件：渲染 mp_workspace 的 main surface，注入窗口上下文并提供非阻塞错误恢复条。

import { useEffect, useState, useSyncExternalStore } from "react"
import { A2uiSurface } from "@a2ui/react"
import { resetUiWorkspace } from "@/lib/a2ui/api"
import { WorkspaceWindowContext, type WorkspaceWindowContextValue } from "@/lib/a2ui/context"
import { Button } from "@/components/ui/button"
import { XIcon } from "@/components/icons"
import {
  WorkspaceController,
  errorSummary,
  getMainWorkspaceController,
  type WorkspaceControllerSnapshot,
} from "@/lib/a2ui/workspace-controller"

export type A2uiWorkspaceProps = {
  /** 主窗口共享的控制器（缺省取全局单例，配合 acquire/release 保证单一 SSE 连接）。 */
  controller?: WorkspaceController
  windowContext: WorkspaceWindowContextValue
}

export function useWorkspaceControllerSnapshot(
  controller: WorkspaceController
): WorkspaceControllerSnapshot {
  return useSyncExternalStore(controller.subscribe, controller.getSnapshot, controller.getSnapshot)
}

export function A2uiWorkspace({ controller: controllerProp, windowContext }: A2uiWorkspaceProps) {
  const [fallbackController] = useState(() => getMainWorkspaceController())
  const controller = controllerProp ?? fallbackController
  const snap = useWorkspaceControllerSnapshot(controller)
  const [resetting, setResetting] = useState(false)

  // 引用计数挂载控制器（若 App 主窗口层已挂载，这里不会新开第二条 SSE，卸载时也不提前断开外层）。
  useEffect(() => controller.acquire(), [controller])

  // 注入窗口级上下文（动作回调与 Provider 都使用同一份，随当前显示会话更新）。
  useEffect(() => {
    controller.setWindowContext(windowContext)
  }, [controller, windowContext])

  async function handleResetDefault() {
    if (resetting) return
    setResetting(true)
    try {
      await resetUiWorkspace("界面错误恢复：恢复默认界面")
      // 后端落盘后会广播 SSE workspace 事件；同时主动对齐一次快照确保立即恢复。
      await controller.reloadSnapshot()
    } catch (err) {
      // 失败仅更新非阻塞错误条，绝不清空本地布局。
      controller.reportError(err, "恢复默认界面失败")
    } finally {
      setResetting(false)
    }
  }

  return (
    <div
      className="flex h-full min-h-0 w-full flex-1 flex-col"
      data-a2ui-workspace="true"
    >
      {snap.error && (
        <div
          role="alert"
          className="flex shrink-0 items-center gap-2 border-b border-border/50 bg-muted/60 px-3 py-1.5 text-xs text-foreground"
        >
          <span className="min-w-0 flex-1 truncate" title={snap.error}>
            {snap.error}
          </span>
          <Button
            className="h-6 shrink-0 rounded-[4px] px-2 text-xs"
            onClick={() => void controller.reloadSnapshot()}
            size="xs"
            type="button"
            variant="outline"
          >
            重新加载
          </Button>
          <Button
            className="h-6 shrink-0 rounded-[4px] px-2 text-xs"
            disabled={resetting}
            onClick={() => void handleResetDefault()}
            size="xs"
            type="button"
            variant="outline"
          >
            {resetting ? "恢复中…" : "恢复默认界面"}
          </Button>
          <button
            aria-label="关闭错误提示"
            className="flex size-5 shrink-0 items-center justify-center rounded-[4px] text-muted-foreground hover:bg-muted hover:text-foreground"
            onClick={() => controller.clearError()}
            type="button"
          >
            <XIcon />
          </button>
        </div>
      )}
      {/* 皮肤色板、圆角与背景由内部 .a2ui-root.a2ui-skin-<id> 承担；
          官方 A2uiSurface 会在根组件外再包一层 display:contents 的 <a2ui-react-*> 元素，
          高度与 flex 伸展由 base.css 的 .a2ui-root 规则直接处理，这里只做无套盒的 flex 高度传递。 */}
      <div className="flex h-full min-h-0 w-full flex-1 flex-col overflow-hidden">
        <WorkspaceWindowContext.Provider value={windowContext}>
          {snap.surface ? (
            <A2uiSurface surface={snap.surface as never} />
          ) : (
            <div className="flex flex-1 items-center justify-center text-xs text-muted-foreground" role="status">
              {snap.loading ? "正在载入主工作区…" : "主工作区尚未就绪"}
            </div>
          )}
        </WorkspaceWindowContext.Provider>
      </div>
    </div>
  )
}
