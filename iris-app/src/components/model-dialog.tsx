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
import { putProvider } from "@/lib/api"
import type { AppState } from "@/lib/types"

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

  // 只在「打开」这一刻用当前配置回填（API key 永不复显）；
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
  }, [open])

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
      setError("首次配置需要填写 API key。")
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
                ? "修改模型名或接口地址。API key 留空表示不变。"
                : "填写模型名、接口地址与 API key 后即可开始对话。"}
            </DialogDescription>
          </DialogHeader>

          <FieldGroup className="gap-4">
            <Field>
              <FieldLabel htmlFor="provider-model">模型名</FieldLabel>
              <Input
                autoComplete="off"
                id="provider-model"
                onChange={(event) => setModel(event.target.value)}
                placeholder="deepseek-chat"
                value={model}
              />
            </Field>
            <Field>
              <FieldLabel htmlFor="provider-base-url">接口地址</FieldLabel>
              <Input
                autoComplete="off"
                id="provider-base-url"
                onChange={(event) => setBaseUrl(event.target.value)}
                placeholder="https://api.deepseek.com"
                value={baseUrl}
              />
            </Field>
            <Field>
              <FieldLabel htmlFor="provider-api-key">API key</FieldLabel>
              <Input
                autoComplete="off"
                id="provider-api-key"
                onChange={(event) => setApiKey(event.target.value)}
                placeholder={configured ? "留空表示不变" : "sk-..."}
                type="password"
                value={apiKey}
              />
            </Field>
            {error && <FieldError>{error}</FieldError>}
          </FieldGroup>

          <DialogFooter>
            <Button disabled={saving} type="submit">
              {saving ? "保存中…" : "保存"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}
