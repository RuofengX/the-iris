// 模型配置表单。未配置时不可关闭（无关闭按钮、点遮罩 / Esc 不关）。

import { useEffect, useRef, useState, type FormEvent } from "react"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import {
  Field,
  FieldError,
  FieldGroup,
  FieldLabel,
} from "@/components/ui/field"
import { Input } from "@/components/ui/input"
import { Switch } from "@/components/ui/switch"
import { getWorkspace, putProvider, updateCompactConfig } from "@/lib/api"
import type { AppState, CompactConfig } from "@/lib/types"

export type ModelDialogProps = {
  open: boolean
  configured: boolean
  state: AppState | null
  onOpenChange: (open: boolean) => void
  onSaved: () => void | Promise<void>
}

export function ModelDialog({
  open,
  configured,
  state,
  onOpenChange,
  onSaved,
}: ModelDialogProps) {
  const [model, setModel] = useState(state?.model ?? "")
  const [baseUrl, setBaseUrl] = useState(state?.base_url ?? "")
  const [apiKey, setApiKey] = useState("")
  const [error, setError] = useState<string | null>(null)
  const [saving, setSaving] = useState(false)

  // 上下文折叠设置（工作区级）：打开弹窗时读 /api/workspace，保存调 /api/workspace/compact。
  const [compactEnabled, setCompactEnabled] = useState(true)
  const [compactLimit, setCompactLimit] = useState("128000")
  const [compactError, setCompactError] = useState<string | null>(null)
  const [compactSaving, setCompactSaving] = useState(false)

  // 只在「打开」这一刻用当前配置回填（API 密钥 永不复显）；
  // 打开期间的 state 变化不会把正在输入的内容冲掉。
  const latest = useRef(state)
  latest.current = state
  useEffect(() => {
    if (!open) {
      return
    }
    setModel(latest.current?.model ?? "")
    setBaseUrl(latest.current?.base_url ?? "")
    setApiKey("")
    setError(null)
    setCompactError(null)
  }, [open])

  // 每次打开弹窗拉一次工作区折叠配置（接口未上线时保持默认值不报错）。
  useEffect(() => {
    if (!open) return
    let disposed = false
    void getWorkspace()
      .then((ws) => {
        if (disposed || !ws?.compact) return
        setCompactEnabled(ws.compact.enabled !== false)
        setCompactLimit(String(ws.compact.model_context_limit ?? 128000))
      })
      .catch(() => {
        // 旧后端没有 /api/workspace：保留默认值，不打断模型配置保存。
      })
    return () => {
      disposed = true
    }
  }, [open])

  async function saveCompact() {
    const limit = Number(compactLimit.trim())
    if (!Number.isInteger(limit) || limit <= 0) {
      setCompactError("上下文窗口大小需为正整数")
      return
    }
    setCompactSaving(true)
    setCompactError(null)
    try {
      const patch: Partial<CompactConfig> = { enabled: compactEnabled, model_context_limit: limit }
      const res = await updateCompactConfig(patch)
      if (res?.compact) {
        setCompactEnabled(res.compact.enabled !== false)
        setCompactLimit(String(res.compact.model_context_limit ?? limit))
      }
    } catch (err) {
      setCompactError(err instanceof Error ? err.message : "保存折叠设置失败")
    } finally {
      setCompactSaving(false)
    }
  }

  async function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const nextModel = model.trim()
    const nextBaseUrl = baseUrl.trim()
    const nextApiKey = apiKey.trim()

    if (!nextModel) {
      setError("请填写模型名。")
      return
    }
    if (!nextBaseUrl) {
      setError("请填写接口地址。")
      return
    }
    if (!configured && !nextApiKey) {
      setError("首次配置需要填写 API 密钥。")
      return
    }

    setSaving(true)
    setError(null)
    try {
      await putProvider({
        model: nextModel,
        base_url: nextBaseUrl,
        api_key: nextApiKey,
      })
      await onSaved()
      onOpenChange(false)
    } catch (err) {
      setError(err instanceof Error ? err.message : "保存失败。")
    } finally {
      setSaving(false)
    }
  }

  return (
    <Dialog
      onOpenChange={(next) => {
        // 未配置时不允许通过遮罩 / Esc / 关闭按钮关闭。
        if (next || configured) {
          onOpenChange(next)
        }
      }}
      open={open}
    >
      <DialogContent
        onEscapeKeyDown={(event) => {
          if (!configured) {
            event.preventDefault()
          }
        }}
        onInteractOutside={(event) => {
          if (!configured) {
            event.preventDefault()
          }
        }}
        showCloseButton={configured}
      >
        <form className="flex flex-col gap-4" onSubmit={handleSubmit}>
          <DialogHeader>
            <DialogTitle>{configured ? "模型配置" : "配置模型"}</DialogTitle>
            <DialogDescription>
              {configured
                ? "API 密钥留空时，继续使用已保存的密钥。"
                : "填写模型名、接口地址与 API 密钥后即可开始对话。"}
            </DialogDescription>
          </DialogHeader>

          <FieldGroup className="gap-3">
            <Field className="gap-2">
              <FieldLabel className="text-xs leading-4" htmlFor="provider-model">
                模型名
              </FieldLabel>
              <Input
                autoComplete="off"
                className="h-action px-2.5 font-mono text-xs"
                id="provider-model"
                onChange={(event) => setModel(event.target.value)}
                placeholder="deepseek-chat"
                value={model}
              />
            </Field>
            <Field className="gap-2">
              <FieldLabel className="text-xs leading-4" htmlFor="provider-base-url">
                接口地址
              </FieldLabel>
              <Input
                autoComplete="off"
                className="h-action px-2.5 font-mono text-xs"
                id="provider-base-url"
                onChange={(event) => setBaseUrl(event.target.value)}
                placeholder="https://api.deepseek.com"
                value={baseUrl}
              />
            </Field>
            <Field className="gap-2">
              <FieldLabel className="text-xs leading-4" htmlFor="provider-api-key">
                API 密钥
              </FieldLabel>
              <Input
                autoComplete="off"
                className="h-action px-2.5 font-mono text-xs"
                id="provider-api-key"
                onChange={(event) => setApiKey(event.target.value)}
                placeholder={configured ? "保留现有密钥" : "输入 API 密钥"}
                type="password"
                value={apiKey}
              />
            </Field>
            {error && <FieldError className="text-xs leading-4">{error}</FieldError>}
          </FieldGroup>

          <DialogFooter>
            <Button className="h-action px-4" disabled={saving} size="sm" type="submit" variant="default">
              {saving ? "保存中…" : "保存"}
            </Button>
          </DialogFooter>
        </form>

        {configured && (<form className="flex flex-col gap-3 border-t border-border/60 pt-3" onSubmit={(event) => { event.preventDefault(); void saveCompact() }}>
          <div className="flex flex-col gap-1">
            <h3 className="text-xs font-medium text-foreground">上下文折叠</h3>
            <p className="text-caption leading-4 text-muted-foreground">
              每个会话默认开启上下文折叠，只精简模型看到的视图，不删除原始对话。
            </p>
          </div>
          <FieldGroup className="gap-3">
            <Field className="gap-2">
              <div className="flex items-center justify-between gap-2">
                <FieldLabel className="text-xs leading-4" htmlFor="compact-enabled">
                  启用上下文折叠
                </FieldLabel>
                <Switch
                  id="compact-enabled"
                  checked={compactEnabled}
                  onCheckedChange={setCompactEnabled}
                />
              </div>
            </Field>
            <Field className="gap-2">
              <FieldLabel className="text-xs leading-4" htmlFor="compact-limit">
                模型上下文窗口大小（tokens）
              </FieldLabel>
              <Input
                autoComplete="off"
                className="h-action px-2.5 font-mono text-xs"
                id="compact-limit"
                inputMode="numeric"
                onChange={(event) => setCompactLimit(event.target.value)}
                placeholder="128000"
                value={compactLimit}
              />
            </Field>
            {compactError && <FieldError className="text-xs leading-4">{compactError}</FieldError>}
          </FieldGroup>
          <div className="flex items-center justify-end gap-2">
            <Button
              className="h-action px-3"
              disabled={compactSaving}
              size="sm"
              type="submit"
              variant="outline"
            >
              {compactSaving ? "保存中…" : "保存折叠设置"}
            </Button>
          </div>
        </form>)}
      </DialogContent>
    </Dialog>
  )
}
