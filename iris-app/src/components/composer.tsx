// 底部输入区：工具便当盒 + 输入框 + 状态小字。

import {
  PromptInput,
  PromptInputBody,
  PromptInputFooter,
  PromptInputSubmit,
  PromptInputTextarea,
  PromptInputTools,
  type PromptInputMessage,
} from "@/components/ai-elements/prompt-input"
import { Spinner } from "@/components/ui/spinner"
import { ToolBento } from "@/components/tool-bento"
import type { AppState } from "@/lib/types"

export type ComposerProps = {
  state: AppState | null
  streaming: boolean
  onSubmit: (text: string) => void
  onStop: () => void
  onToolsChange: (tools: Record<string, boolean>) => void
}

export function Composer({
  state,
  streaming,
  onSubmit,
  onStop,
  onToolsChange,
}: ComposerProps) {
  function handleSubmit(message: PromptInputMessage) {
    const text = message.text.trim()
    if (!text || streaming) {
      return
    }
    onSubmit(text)
  }

  return (
    <div className="mx-auto w-full max-w-[760px] shrink-0 px-4 pb-3">
      <div className="flex flex-col gap-2">
        {state && <ToolBento onChange={onToolsChange} state={state} />}

        <PromptInput onSubmit={handleSubmit}>
          <PromptInputBody>
            <PromptInputTextarea
              className="max-h-48 min-h-[72px]"
              disabled={streaming}
              placeholder="输入消息，Enter 发送，Shift+Enter 换行"
            />
          </PromptInputBody>
          <PromptInputFooter>
            <PromptInputTools>
              {streaming && (
                <span className="flex items-center gap-1.5 text-muted-foreground text-xs">
                  <Spinner className="size-3" />
                  正在回复
                </span>
              )}
            </PromptInputTools>
            <PromptInputSubmit
              onStop={streaming ? onStop : undefined}
              status={streaming ? "streaming" : "ready"}
            />
          </PromptInputFooter>
        </PromptInput>

        <p className="text-center text-muted-foreground text-[11px]">
          Iris 可能出错，请核对重要信息。会话保存在本机。
        </p>
      </div>
    </div>
  )
}
