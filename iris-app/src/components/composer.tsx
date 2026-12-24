// 空会话和对话流共享同一输入框，避免切换布局时丢失输入状态。
import {
  PromptInput, PromptInputBody, PromptInputFooter, PromptInputSubmit,
  PromptInputTextarea, PromptInputTools, type PromptInputMessage,
} from "@/components/ai-elements/prompt-input"
import { Suggestion } from "@/components/ai-elements/suggestion"
import { ArrowUpIcon, BotIcon, ChartIcon, ChevronDownIcon, NetworkIcon, ShieldCheckIcon } from "@/components/icons"
import { IrisMark } from "@/components/iris-mark"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"

const suggestions = [
  [ChartIcon, "生成进度卡片", "生成本周任务进度卡片"],
  [BotIcon, "列出子代理", "列出可用的子代理"],
  [NetworkIcon, "查看配对设备", "查看已配对设备"],
  [ShieldCheckIcon, "工具与权限", "查看工具与权限"],
] as const

export type ComposerProps = {
  model?: string | null
  streaming: boolean
  empty: boolean
  onConfigure: () => void
  onSuggestion: (text: string) => void
  onSubmit: (text: string) => void
  onStop: () => void
  placeholder?: string
}

export function Composer({ model, streaming, empty, onConfigure, onSuggestion, onSubmit, onStop, placeholder }: ComposerProps) {
  function handleSubmit(message: PromptInputMessage) {
    const text = message.text.trim()
    if (text && !streaming) onSubmit(text)
  }

  return (
    <div className="composer-shell" data-empty={empty}>
      <div className="app-column-inner">
        {empty && (
          <div className="welcome text-center">
            <IrisMark className="mx-auto size-8 text-primary" />
            <h1>今天想做点什么？</h1>
          </div>
        )}
        <PromptInput onSubmit={handleSubmit}>
          <PromptInputBody>
            <PromptInputTextarea
              rows={1}
              className="min-h-8 max-h-36 resize-none overflow-x-hidden px-3 pt-2 pb-1 text-reading leading-5"
              aria-label="输入消息"
              disabled={streaming}
              placeholder={placeholder ?? "输入消息或描述任务…"}
            />
          </PromptInputBody>
          <PromptInputFooter className="px-2 pt-0.5 pb-2">
            <PromptInputTools>
              <Button onClick={onConfigure} variant="ghost" size="sm" type="button" title="模型配置" className="h-6 min-w-0 shrink rounded-sm px-1.5 text-caption font-normal text-muted-foreground hover:text-foreground">
                <BotIcon className="size-3 text-primary" />
                <span className="truncate">{model || "配置模型"}</span>
                <ChevronDownIcon className="size-3 text-muted-foreground/60" />
              </Button>
              {streaming && <span className="flex shrink-0 items-center gap-1 text-caption"><Spinner className="size-3" />正在回复</span>}
            </PromptInputTools>
            <span className="composer-hint ml-auto mr-2.5 text-caption text-muted-foreground">Shift + Enter 换行</span>
            <PromptInputSubmit
              aria-label={streaming ? "停止回复" : "发送消息"}
              title={streaming ? "停止回复" : "发送消息 (Enter)"}
              className="size-6 rounded-sm p-0"
              size="icon-sm"
              variant={streaming ? "destructive" : "default"}
              onStop={streaming ? onStop : undefined}
              status={streaming ? "streaming" : "ready"}
            >
              {streaming ? undefined : <ArrowUpIcon className="size-3.5" strokeWidth={1.8} />}
            </PromptInputSubmit>
          </PromptInputFooter>
        </PromptInput>
        {empty && (
          <div className="suggestions mt-3 flex flex-wrap justify-center gap-1.5">
            {suggestions.map(([Icon, label, text]) => (
              <Suggestion key={text} className="h-7 gap-1 rounded-sm text-caption font-normal has-[>svg]:px-2.5" title={text} onClick={onSuggestion} suggestion={text}>
                <Icon className="size-3 text-primary" strokeWidth={1.6} />{label}
              </Suggestion>
            ))}
          </div>
        )}
      </div>
    </div>
  )
}
