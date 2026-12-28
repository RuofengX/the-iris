// 空会话和对话流共享同一输入框，避免切换布局时丢失输入状态。
// 模型输出中途不锁输入框：Enter 或「插话」按钮投递 steer 引导，右侧独立「停止」按钮立即打断当前输出。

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
  /** 是否显示左下角模型配置按钮（副窗口/内嵌子会话视图不提供模型设置）。 */
  showModelButton?: boolean
}

export function Composer({ model, streaming, empty, onConfigure, onSuggestion, onSubmit, onStop, placeholder, showModelButton = true }: ComposerProps) {
  function handleSubmit(message: PromptInputMessage) {
    const text = message.text.trim()
    if (text) onSubmit(text)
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
              className="composer-textarea min-h-10 max-h-36 resize-none overflow-x-hidden px-2.5 py-2.5 text-reading leading-5"
              aria-label="输入消息"
              placeholder={streaming ? "正在回复中，输入可直接插话引导（Enter 发送）…" : (placeholder ?? "输入消息或描述任务…")}
            />
          </PromptInputBody>
          <PromptInputFooter className="composer-footer px-2.5 pt-0 pb-2.5">
            <PromptInputTools>
              {showModelButton && (
                <Button onClick={onConfigure} variant="ghost" size="sm" type="button" title="模型配置" className="composer-model-btn h-6 min-w-0 shrink rounded-sm px-1.5 text-caption font-normal text-muted-foreground hover:text-foreground">
                  <BotIcon className="size-3.5 shrink-0 text-primary" />
                  <span className="truncate leading-4">{model || "配置模型"}</span>
                  <ChevronDownIcon className="size-3 shrink-0 text-muted-foreground/60" />
                </Button>
              )}
              {streaming && <span className="flex shrink-0 items-center gap-1 text-caption"><Spinner className="size-3" />正在回复 · 可插话</span>}
            </PromptInputTools>
            {/* 右侧提示与操作按钮收成一组：避免提示文字在窄容器隐藏后，space-between 把插话按钮甩到中间 */}
            <div className="composer-end-group ml-auto flex shrink-0 items-center gap-2">
              <span className="composer-hint text-caption leading-4 text-muted-foreground">Shift + Enter 换行</span>
              {streaming && (
                <Button
                  aria-label="中途插话引导"
                  className="size-6 shrink-0 rounded-sm p-0"
                  size="icon-sm"
                  title="插话引导：打断当前输出并按你的新指令继续（Enter 同效）"
                  type="submit"
                  variant="secondary"
                >
                  <ArrowUpIcon className="size-3.5" strokeWidth={1.8} />
                </Button>
              )}
              {streaming ? (
                <Button
                  aria-label="停止回复"
                  className="size-6 shrink-0 rounded-sm p-0"
                  onClick={onStop}
                  size="icon-sm"
                  title="停止：立即打断当前模型输出"
                  type="button"
                  variant="destructive"
                >
                  <span className="size-2.5 rounded-[1px] bg-current" />
                </Button>
              ) : (
                <PromptInputSubmit
                  aria-label="发送消息"
                  title="发送消息 (Enter)"
                  className="composer-send-btn size-6 shrink-0 rounded-sm p-0"
                  size="icon-sm"
                  status="ready"
                >
                  <ArrowUpIcon className="size-3.5" strokeWidth={1.8} />
                </PromptInputSubmit>
              )}
            </div>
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
