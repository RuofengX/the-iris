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
import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectLabel,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"
import { getWorkspace, pickBrowserExecutable, getBrowserSettings, putProvider, saveBrowserSettings, updateCompactConfig } from "@/lib/api"
import { resetUiWorkspace, undoUiWorkspace } from "@/lib/a2ui/api"
import { changeUiExperimental, changeUiMode, changeUiStyle, useUiMode } from "@/lib/a2ui/ui-mode-store"
import { A2UI_STYLES, type A2uiStyle, type UiMode } from "@/lib/a2ui/types"
import { isNothingToUndoError, getMainWorkspaceController } from "@/lib/a2ui/workspace-controller"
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

  // 界面主题（一级 mode / 二级 A2UI 风格）：立即落盘生效，失败不改共享 store 即天然回滚。
  const { mode: uiMode, style: uiStyle, experimental } = useUiMode()
  const [experimentalBusy, setExperimentalBusy] = useState(false)
  const [experimentalError, setExperimentalError] = useState<string | null>(null)
  const [uiModeBusy, setUiModeBusy] = useState(false)
  const [uiStyleBusy, setUiStyleBusy] = useState(false)
  const [uiModeError, setUiModeError] = useState<string | null>(null)
  const [uiStyleError, setUiStyleError] = useState<string | null>(null)
  const [wsActionBusy, setWsActionBusy] = useState<"undo" | "reset" | "decorate" | null>(null)
  const [wsActionMsg, setWsActionMsg] = useState<string | null>(null)
  const [resetConfirm, setResetConfirm] = useState(false)
  // 浏览器可执行文件路径与启动超时（独立保存，支持手动填或原生文件框选择）。
  const [browserExe, setBrowserExe] = useState("")
  const [browserTimeout, setBrowserTimeout] = useState("60")
  const [browserEffective, setBrowserEffective] = useState<string | null>(null)
  const [browserError, setBrowserError] = useState<string | null>(null)
  const [browserSaving, setBrowserSaving] = useState(false)
  const [browserPicking, setBrowserPicking] = useState(false)
  const [browserSavedTip, setBrowserSavedTip] = useState(false)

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
    setUiModeError(null)
    setUiStyleError(null)
    setWsActionMsg(null)
    setResetConfirm(false)
    setBrowserError(null)
    setBrowserSavedTip(false)
  }, [open])

  useEffect(() => {
    if (!resetConfirm) return
    const timer = window.setTimeout(() => setResetConfirm(false), 4000)
    return () => window.clearTimeout(timer)
  }, [resetConfirm])

  async function handleModeSelect(next: UiMode) {
    if (next === uiMode || uiModeBusy) return
    setUiModeBusy(true)
    setUiModeError(null)
    try {
      await changeUiMode(next)
    } catch (err) {
      setUiModeError(err instanceof Error ? err.message : "界面主题切换失败")
    } finally {
      setUiModeBusy(false)
    }
  }

  async function handleExperimentalChange(next: boolean) {
    if (experimentalBusy) return
    setExperimentalBusy(true)
    setExperimentalError(null)
    try {
      await changeUiExperimental(next)
    } catch (err) {
      setExperimentalError(err instanceof Error ? err.message : "实验性功能开关保存失败")
    } finally {
      setExperimentalBusy(false)
    }
  }

  async function handleStyleSelect(next: A2uiStyle) {
    if (next === uiStyle || uiStyleBusy) return
    setUiStyleBusy(true)
    setUiStyleError(null)
    try {
      await changeUiStyle(next)
    } catch (err) {
      setUiStyleError(err instanceof Error ? err.message : "A2UI 风格切换失败")
    } finally {
      setUiStyleBusy(false)
    }
  }

  async function handleUndoWorkspace() {
    if (wsActionBusy) return
    setWsActionBusy("undo")
    setWsActionMsg(null)
    try {
      await undoUiWorkspace("设置弹窗撤销上次界面调整")
      await getMainWorkspaceController().reloadSnapshot()
      setWsActionMsg("已撤销上次界面调整")
    } catch (err) {
      setWsActionMsg(isNothingToUndoError(err) ? "没有可撤销的界面调整" : (err instanceof Error ? err.message : "撤销失败"))
    } finally {
      setWsActionBusy(null)
    }
  }

  async function handleDecorateWorkspace() {
    if (wsActionBusy) return
    setWsActionBusy("decorate")
    setWsActionMsg(null)
    try {
      const ok = await getMainWorkspaceController().requestDecorations()
      setWsActionMsg(ok ? "已发送装修请求，模型正在处理" : "当前窗口会话未就绪，无法装修")
    } catch (err) {
      setWsActionMsg(err instanceof Error ? err.message : "装修请求发送失败")
    } finally {
      setWsActionBusy(null)
    }
  }

  async function handleResetWorkspace() {
    if (wsActionBusy) return
    if (!resetConfirm) {
      setResetConfirm(true)
      return
    }
    setResetConfirm(false)
    setWsActionBusy("reset")
    setWsActionMsg(null)
    try {
      await resetUiWorkspace("设置弹窗恢复默认界面")
      await getMainWorkspaceController().reloadSnapshot()
      setWsActionMsg("已恢复默认界面")
    } catch (err) {
      setWsActionMsg(err instanceof Error ? err.message : "恢复默认界面失败")
    } finally {
      setWsActionBusy(null)
    }
  }

  // 每次打开弹窗拉一次浏览器设置。
  useEffect(() => {
    if (!open) return
    let disposed = false
    void getBrowserSettings()
      .then((s) => {
        if (disposed || !s) return
        setBrowserExe(s.executable ?? "")
        setBrowserTimeout(String(s.startup_timeout_secs ?? 60))
        setBrowserEffective(s.effective_executable ?? null)
      })
      .catch(() => {})
    return () => {
      disposed = true
    }
  }, [open])

  async function handlePickBrowserExe() {
    setBrowserPicking(true)
    setBrowserError(null)
    try {
      const picked = await pickBrowserExecutable()
      if (picked) setBrowserExe(picked)
    } catch (err) {
      setBrowserError(err instanceof Error ? err.message : "打开文件选择框失败，请手动粘贴路径")
    } finally {
      setBrowserPicking(false)
    }
  }

  async function saveBrowser() {
    const secs = Number(browserTimeout.trim())
    if (!Number.isInteger(secs) || secs < 5 || secs > 300) {
      setBrowserError("启动等待超时需为 5 到 300 之间的整数秒")
      return
    }
    setBrowserSaving(true)
    setBrowserError(null)
    try {
      const saved = await saveBrowserSettings({
        executable: browserExe.trim(),
        startup_timeout_secs: secs,
      })
      setBrowserExe(saved.executable ?? "")
      setBrowserTimeout(String(saved.startup_timeout_secs ?? secs))
      setBrowserEffective(saved.effective_executable ?? null)
      setBrowserSavedTip(true)
    } catch (err) {
      setBrowserError(err instanceof Error ? err.message : "保存浏览器设置失败")
    } finally {
      setBrowserSaving(false)
    }
  }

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
        className="max-h-[85vh] overflow-y-auto"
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
            <DialogTitle>{configured ? "设置" : "配置模型"}</DialogTitle>
            <DialogDescription>
              {configured
                ? "模型、上下文折叠与浏览器设置。API 密钥留空时继续使用已保存的密钥。"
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

        {configured && (
          <div className="flex flex-col gap-2 border-t border-border/50 pt-3">
            <div className="flex items-center justify-between gap-2">
              <div className="flex flex-col gap-1">
                <h3 className="text-xs font-medium text-foreground">实验性功能</h3>
                <p className="text-caption leading-4 text-muted-foreground">
                  开启后可使用 A2UI 响应式界面主题与 AI 界面装修（仍在完善中）。
                </p>
              </div>
              <Switch
                aria-label="实验性功能"
                checked={experimental}
                disabled={experimentalBusy}
                onCheckedChange={(next) => void handleExperimentalChange(next)}
              />
            </div>
            {experimentalError && <FieldError className="text-xs leading-4">{experimentalError}</FieldError>}
          </div>
        )}

        {configured && experimental && (
          <div className="flex flex-col gap-3 border-t border-border/50 pt-3">
            <div className="flex flex-col gap-1">
              <h3 className="text-xs font-medium text-foreground">界面主题</h3>
              <p className="text-caption leading-4 text-muted-foreground">
                切换后立即生效并同步到其他主窗口；二级风格仅作用于 A2UI 主工作区。
              </p>
            </div>

            <div role="radiogroup" aria-label="界面主题" className="flex items-center gap-1">
              {(
                [
                  { value: "preset_compact", label: "预设紧凑" },
                  { value: "a2ui_responsive", label: "A2UI 响应式" },
                ] as const
              ).map((item) => {
                const selected = uiMode === item.value
                return (
                  <button
                    key={item.value}
                    type="button"
                    role="radio"
                    aria-checked={selected}
                    disabled={uiModeBusy}
                    onClick={() => void handleModeSelect(item.value)}
                    className={`h-action flex-1 rounded-[4px] border px-2.5 text-xs leading-4 transition-colors disabled:opacity-60 ${
                      selected
                        ? "border-primary/50 bg-primary/10 font-medium text-foreground"
                        : "border-border/60 bg-transparent text-muted-foreground hover:text-foreground"
                    }`}
                  >
                    {item.label}
                  </button>
                )
              })}
            </div>
            {uiModeError && <FieldError className="text-xs leading-4">{uiModeError}</FieldError>}

            {uiMode === "a2ui_responsive" && (
              <>
                <div className="flex flex-col gap-1.5">
                  <span className="text-xs leading-4 text-foreground">A2UI 风格</span>
                  <Select
                    value={uiStyle}
                    onValueChange={(value) => void handleStyleSelect(value as A2uiStyle)}
                    disabled={uiStyleBusy}
                  >
                    <SelectTrigger
                      aria-label="A2UI 风格"
                      className="h-action w-full rounded-[4px] px-2.5 text-xs leading-4"
                      size="default"
                    >
                      <SelectValue placeholder="选择 A2UI 风格" />
                    </SelectTrigger>
                    <SelectContent className="rounded-[4px]">
                      <SelectGroup>
                        <SelectLabel>A2UI 与套件风格</SelectLabel>
                        {A2UI_STYLES.slice(0, 6).map((item) => (
                          <SelectItem key={item.id} value={item.id} className="min-h-6 py-1 text-xs">
                            <span className="flex items-center gap-2">
                              <span className="size-2.5 shrink-0 rounded-full" style={{ backgroundColor: item.swatch }} />
                              <span>{item.label}</span>
                            </span>
                          </SelectItem>
                        ))}
                      </SelectGroup>
                      <SelectGroup>
                        <SelectLabel>Voidable 主题系列</SelectLabel>
                        {A2UI_STYLES.slice(6).map((item) => (
                          <SelectItem key={item.id} value={item.id} className="min-h-6 py-1 text-xs">
                            <span className="flex items-center gap-2">
                              <span className="size-2.5 shrink-0 rounded-full" style={{ backgroundColor: item.swatch }} />
                              <span>{item.label}</span>
                            </span>
                          </SelectItem>
                        ))}
                      </SelectGroup>
                    </SelectContent>
                  </Select>
                </div>
                {uiStyleError && <FieldError className="text-xs leading-4">{uiStyleError}</FieldError>}

                <div className="flex flex-col gap-1">
                  <p className="text-caption leading-4 text-muted-foreground">
                    画板覆盖侧栏、对话流与输入框（标题栏固定不变）。初始为未装修的简陋骨架，配色由所选 A2UI 风格决定。
                  </p>
                  <div>
                    <Button
                      className="h-action rounded-[4px] px-2.5 text-xs"
                      disabled={wsActionBusy !== null}
                      onClick={() => void handleDecorateWorkspace()}
                      size="sm"
                      type="button"
                    >
                      {wsActionBusy === "decorate" ? "正在发起装修…" : "让 AI 装修界面"}
                    </Button>
                  </div>
                </div>

                <div className="flex flex-col gap-1.5">
                  <div className="flex items-center gap-2">
                    <Button
                      className="h-action rounded-[4px] px-2.5 text-xs"
                      disabled={wsActionBusy !== null}
                      onClick={() => void handleUndoWorkspace()}
                      size="sm"
                      type="button"
                      variant="outline"
                    >
                      {wsActionBusy === "undo" ? "撤销中…" : "撤销上次界面调整"}
                    </Button>
                    <Button
                      className={`h-action rounded-[4px] px-2.5 text-xs ${resetConfirm ? "border-destructive/60 text-destructive" : ""}`}
                      disabled={wsActionBusy !== null}
                      onClick={() => void handleResetWorkspace()}
                      size="sm"
                      type="button"
                      variant="outline"
                    >
                      {wsActionBusy === "reset" ? "恢复中…" : resetConfirm ? "确认恢复默认？" : "恢复默认界面"}
                    </Button>
                  </div>
                  {wsActionMsg && (
                    <span role="status" className="text-caption leading-4 text-muted-foreground">{wsActionMsg}</span>
                  )}
                </div>
              </>
            )}
          </div>
        )}
        <form
          className="flex flex-col gap-3 border-t border-border/60 pt-3"
          onSubmit={(event) => {
            event.preventDefault()
            void saveBrowser()
          }}
        >
          <div className="flex flex-col gap-1">
            <h3 className="text-xs font-medium text-foreground">浏览器设置</h3>
            <p className="text-caption leading-4 text-muted-foreground">
              指定 Chromium 兼容（启动参数与 CDP 和 Chrome 一致）的浏览器 exe。留空则自动探测 Chrome/Chromium；不会自动拉起浏览器。
            </p>
          </div>
          <FieldGroup className="gap-3">
            <Field className="gap-2">
              <FieldLabel className="text-xs leading-4" htmlFor="browser-executable">
                浏览器可执行文件路径
              </FieldLabel>
              <div className="flex items-center gap-2">
                <Input
                  autoComplete="off"
                  className="h-action flex-1 px-2.5 font-mono text-xs"
                  id="browser-executable"
                  onChange={(event) => {
                    setBrowserExe(event.target.value)
                    setBrowserSavedTip(false)
                  }}
                  placeholder="留空自动探测；或填浏览器 exe 绝对路径"
                  value={browserExe}
                />
                <Button
                  className="h-action shrink-0 px-3"
                  disabled={browserPicking}
                  onClick={() => void handlePickBrowserExe()}
                  size="sm"
                  type="button"
                  variant="outline"
                >
                  {browserPicking ? "选择中…" : "浏览…"}
                </Button>
              </div>
              {browserEffective && (
                <p className="text-caption leading-4 text-muted-foreground break-all">
                  当前生效：{browserEffective}
                </p>
              )}
            </Field>
            <Field className="gap-2">
              <FieldLabel className="text-xs leading-4" htmlFor="browser-timeout">
                启动等待超时（秒，5–300）
              </FieldLabel>
              <Input
                autoComplete="off"
                className="h-action px-2.5 font-mono text-xs"
                id="browser-timeout"
                inputMode="numeric"
                onChange={(event) => {
                  setBrowserTimeout(event.target.value)
                  setBrowserSavedTip(false)
                }}
                placeholder="60"
                value={browserTimeout}
              />
            </Field>
            {browserError && <FieldError className="text-xs leading-4">{browserError}</FieldError>}
          </FieldGroup>
          <div className="flex items-center justify-end gap-2">
            {browserSavedTip && (
              <span className="text-caption leading-4 text-muted-foreground">已保存，对新启动的浏览器生效</span>
            )}
            <Button
              className="h-action px-3"
              disabled={browserSaving}
              size="sm"
              type="submit"
              variant="outline"
            >
              {browserSaving ? "保存中…" : "保存浏览器设置"}
            </Button>
          </div>
        </form>
      </DialogContent>
    </Dialog>
  )
}
