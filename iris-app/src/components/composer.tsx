// 底部输入区：输入框 + 状态小字。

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

export type ComposerProps = {
  model?: string | null
  streaming: boolean
  onSubmit: (text: string) => void
  onStop: () => void
}

export function Composer({ model, streaming, onSubmit, onStop }: ComposerProps) {
  function handleSubmit(message: PromptInputMessage) {
    const text = message.text.trim()
    if (!text || streaming) {
      return
    }
    onSubmit(text)
  }

  return (
    <div className="composer-shell app-column-inner relative z-10 shrink-0 pt-1.5 pb-2.5">
      <div className="flex flex-col gap-1.5">
        <PromptInput onSubmit={handleSubmit}>
          <PromptInputBody>
            <PromptInputTextarea
              className="max-h-40 min-h-[44px] resize-none overflow-x-hidden pt-3.5 pb-2 text-[13px] leading-5"
              disabled={streaming}
              placeholder="输入消息，Enter 发送，Shift+Enter 换行"
            />
          </PromptInputBody>
          <PromptInputFooter>
            <PromptInputTools>
              {model && (
                <span className="-ml-1.5 rounded-[4px] bg-muted/70 px-1.5 py-0.5 font-mono text-[10.5px] text-muted-foreground">
                  {model}
                </span>
              )}
              {streaming && (
                <span className="flex items-center gap-1.5 text-muted-foreground text-xs">
                  <Spinner className="size-3" />
                  正在回复
                </span>
              )}
            </PromptInputTools>
            <PromptInputSubmit
              className="size-[26px] p-0"
              size="icon-xs"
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
