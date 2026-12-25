// 新建会话弹窗：点击侧栏「新建会话」后弹出，便当盒式大卡片网格选择要启动的智能体。
// 网格内也可直接「新建智能体卡」并选择头像（emoji 或默认机器人符号），或给已有卡片更换头像。

import { useEffect, useMemo, useRef, useState, type FormEvent } from "react"
import { PlusIcon } from "@/components/icons"
import { AgentAvatar } from "@/components/agent-avatar"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Field, FieldError, FieldGroup, FieldLabel } from "@/components/ui/field"
import { Input } from "@/components/ui/input"
import { Textarea } from "@/components/ui/textarea"
import { createAgentCard, patchAgentCard } from "@/lib/api"
import {
  AGENT_AVATAR_PRESETS,
  cleanAgentIcon,
  isAvatarPresetIcon,
  isValidAgentCardId,
  suggestAgentCardId,
} from "@/lib/agent-icon"
import type { AgentInfo } from "@/lib/types"
import { cn } from "@/lib/utils"

type DialogView =
  | { kind: "pick" }
  | { kind: "create" }
  | { kind: "icon"; agent: AgentInfo }

export type NewConversationDialogProps = {
  open: boolean
  onOpenChange: (open: boolean) => void
  agents: AgentInfo[]
  onSelectAgent: (agentRef: string) => void | Promise<void>
  onAgentsChanged: () => void | Promise<void>
}

function cardSubLabel(agent: AgentInfo): string {
  if (agent.description?.trim()) return agent.description.trim()
  if (agent.model && agent.model !== "default") return agent.model
  return agent.ref === "local:iris" || agent.card_id === "iris" ? "默认卡" : "自建卡"
}

/** 头像选择器：图标集预设（矢量图标）+ 可选自定义 emoji。 */
function IconPicker({
  value,
  onChange,
}: {
  value: string
  onChange: (next: string) => void
}) {
  const customEmoji = value && !isAvatarPresetIcon(value) ? value : ""
  return (
    <div className="flex flex-col gap-2.5">
      <div className="flex items-center gap-3">
        <AgentAvatar icon={value} size="lg" />
        <div className="flex min-w-0 flex-1 flex-col gap-1">
          <Input
            aria-label="自定义 emoji"
            className="h-8 text-xs"
            maxLength={24}
            onChange={(event) => onChange(cleanAgentIcon(event.target.value))}
            placeholder="自定义 emoji（留空用默认机器人图标）"
            value={customEmoji}
          />
          <span className="text-caption leading-4 text-muted-foreground">
            点击下面图标选用，或输入一个彩色 emoji
          </span>
        </div>
      </div>
      <div className="flex flex-wrap gap-1.5">
        {AGENT_AVATAR_PRESETS.map((preset) => (
          <button
            aria-label={`选择头像 ${preset.label}`}
            aria-pressed={value === preset.key || (preset.key === "bot" && !value)}
            className={cn(
              "flex size-9 items-center justify-center rounded-md border transition-colors",
              value === preset.key || (preset.key === "bot" && !value)
                ? "border-primary/50 bg-primary/10"
                : "border-border/60 hover:bg-muted"
            )}
            key={preset.key}
            onClick={() => onChange(preset.key === "bot" ? "" : preset.key)}
            title={preset.label}
            type="button"
          >
            <AgentAvatar icon={preset.key} size="sm" className="border-transparent bg-transparent" />
          </button>
        ))}
      </div>
    </div>
  )
}

export function NewConversationDialog({
  open,
  onOpenChange,
  agents,
  onSelectAgent,
  onAgentsChanged,
}: NewConversationDialogProps) {
  const [view, setView] = useState<DialogView>({ kind: "pick" })
  const [busy, setBusy] = useState(false)
  const [startingRef, setStartingRef] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)

  // 建卡表单状态
  const [name, setName] = useState("")
  const [cardId, setCardId] = useState("")
  const [icon, setIcon] = useState("")
  const [description, setDescription] = useState("")
  const [systemPrompt, setSystemPrompt] = useState("")
  const [editIcon, setEditIcon] = useState("")
  const openedRef = useRef(false)

  // 只在打开那一刻重置到卡片网格；轮询 agents 刷新不会冲掉正在填的表单。
  useEffect(() => {
    if (!open) {
      openedRef.current = false
      return
    }
    if (openedRef.current) return
    openedRef.current = true
    setView({ kind: "pick" })
    setError(null)
    setBusy(false)
    setStartingRef(null)
  }, [open])

  const localAgents = useMemo(
    () => agents.filter((agent) => agent.kind !== "peer"),
    [agents]
  )

  async function runStartAgent(agentRef: string) {
    setStartingRef(agentRef)
    setError(null)
    await onSelectAgent(agentRef)
    onOpenChange(false)
  }

  async function startWithAgent(agentRef: string) {
    if (busy) return
    setBusy(true)
    try {
      await runStartAgent(agentRef)
    } finally {
      setBusy(false)
      setStartingRef(null)
    }
  }

  function openCreateForm() {
    setName("")
    setCardId("")
    setIcon("")
    setDescription("")
    setSystemPrompt("")
    setError(null)
    setView({ kind: "create" })
  }

  async function handleCreateCard(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (busy) return
    const trimmedName = name.trim()
    if (!trimmedName) {
      setError("请填写智能体名称。")
      return
    }
    const finalId = cardId.trim() || suggestAgentCardId(trimmedName)
    if (!isValidAgentCardId(finalId)) {
      setError("卡片 ID 只能包含小写字母、数字和连字符，且不能以连字符开头或结尾。")
      return
    }
    setBusy(true)
    setError(null)
    try {
      const draft: Parameters<typeof createAgentCard>[0] = {
        id: finalId,
        name: trimmedName,
        icon: cleanAgentIcon(icon),
      }
      if (description.trim()) draft.description = description.trim()
      if (systemPrompt.trim()) draft.system_prompt = systemPrompt.trim()
      const created = await createAgentCard(draft)
      await onAgentsChanged()
      setStartingRef(`local:${created.id}`)
      await runStartAgent(`local:${created.id}`)
      setBusy(false)
      setStartingRef(null)
    } catch (err) {
      setError(err instanceof Error ? err.message : "创建智能体卡失败。")
      setBusy(false)
    }
  }

  async function handleSaveIcon(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (busy || view.kind !== "icon") return
    setBusy(true)
    setError(null)
    try {
      await patchAgentCard(view.agent.card_id, { icon: cleanAgentIcon(editIcon) })
      await onAgentsChanged()
      setView({ kind: "pick" })
    } catch (err) {
      setError(err instanceof Error ? err.message : "保存头像失败。")
    } finally {
      setBusy(false)
    }
  }

  return (
    <Dialog onOpenChange={(next) => !busy && onOpenChange(next)} open={open}>
      <DialogContent className="flex max-h-[85dvh] flex-col gap-4 sm:max-w-[680px]">
        {view.kind === "pick" && (
          <>
            <DialogHeader className="shrink-0">
              <DialogTitle>选择智能体启动新会话</DialogTitle>
              <DialogDescription>
                点击一张卡片，就用它开启一段新对话。也可以新建一张智能体卡并挑选头像。
              </DialogDescription>
            </DialogHeader>

            <div className="min-h-0 flex-1 overflow-y-auto pr-0.5">
              {localAgents.length === 0 ? (
                <p className="py-8 text-center text-xs text-muted-foreground">
                  暂无可用智能体，可点击下方「新建智能体卡」创建。
                </p>
              ) : null}
              <div className="grid grid-cols-2 gap-3 sm:grid-cols-3">
                {localAgents.map((agent) => {
                  const starting = startingRef === agent.ref
                  return (
                    <div
                      aria-busy={starting}
                      aria-disabled={busy}
                      className={cn(
                        "group relative flex min-h-[148px] cursor-pointer flex-col justify-between gap-3 rounded-[var(--radius)] border bg-card/80 p-3.5 text-left transition-[background-color,border-color,box-shadow] hover:border-primary/40 hover:bg-muted/50 hover:shadow-sm",
                        busy && !starting && "opacity-60"
                      )}
                      key={agent.ref}
                      onClick={() => void startWithAgent(agent.ref)}
                      onKeyDown={(event) => {
                        if (event.target !== event.currentTarget) return
                        if (event.key !== "Enter" && event.key !== " ") return
                        event.preventDefault()
                        void startWithAgent(agent.ref)
                      }}
                      role="button"
                      tabIndex={busy ? -1 : 0}
                      title={`使用 ${agent.name} 新建会话`}
                    >
                      <div className="flex items-start justify-between gap-2">
                        <AgentAvatar icon={agent.icon} size="lg" />
                        <button
                          aria-label={`更换 ${agent.name} 的头像`}
                          className="rounded px-1.5 py-0.5 text-caption text-muted-foreground/80 transition-colors hover:bg-muted hover:text-foreground"
                          disabled={busy}
                          onClick={(event) => {
                            event.stopPropagation()
                            setEditIcon(agent.icon ?? "")
                            setError(null)
                            setView({ kind: "icon", agent })
                          }}
                          onKeyDown={(event) => event.stopPropagation()}
                          type="button"
                        >
                          换头像
                        </button>
                      </div>
                      <div className="min-w-0">
                        <div className="truncate text-sm font-medium text-foreground">
                          {starting ? `${agent.name} · 启动中…` : agent.name || agent.card_id}
                        </div>
                        <p className="mt-1 line-clamp-2 break-all text-caption leading-4 text-muted-foreground">
                          {cardSubLabel(agent)}
                        </p>
                      </div>
                    </div>
                  )
                })}

                <button
                  className="flex min-h-[148px] flex-col items-center justify-center gap-2 rounded-[var(--radius)] border border-dashed border-border/80 bg-transparent p-3.5 text-muted-foreground transition-colors hover:border-primary/40 hover:bg-muted/40 hover:text-foreground"
                  disabled={busy}
                  onClick={openCreateForm}
                  type="button"
                >
                  <span className="flex size-10 items-center justify-center rounded-full bg-muted">
                    <PlusIcon className="size-5" />
                  </span>
                  <span className="text-xs font-medium">新建智能体卡</span>
                </button>
              </div>
            </div>

            {error && <FieldError>{error}</FieldError>}

            <DialogFooter className="shrink-0">
              <Button
                onClick={() => onOpenChange(false)}
                size="sm"
                type="button"
                variant="outline"
              >
                取消
              </Button>
            </DialogFooter>
          </>
        )}

        {view.kind === "icon" && (
          <form className="flex flex-col gap-4" onSubmit={(event) => void handleSaveIcon(event)}>
            <DialogHeader>
              <DialogTitle>更换「{view.agent.name}」头像</DialogTitle>
              <DialogDescription>头像会显示在会话列表和智能体选择网格里。</DialogDescription>
            </DialogHeader>
            <IconPicker onChange={setEditIcon} value={editIcon} />
            {error && <FieldError>{error}</FieldError>}
            <DialogFooter>
              <Button
                disabled={busy}
                onClick={() => {
                  setError(null)
                  setView({ kind: "pick" })
                }}
                size="sm"
                type="button"
                variant="outline"
              >
                返回
              </Button>
              <Button disabled={busy} size="sm" type="submit">
                {busy ? "保存中…" : "保存头像"}
              </Button>
            </DialogFooter>
          </form>
        )}

        {view.kind === "create" && (
          <form className="flex min-h-0 flex-1 flex-col gap-4" onSubmit={(event) => void handleCreateCard(event)}>
            <DialogHeader className="shrink-0">
              <DialogTitle>新建智能体卡</DialogTitle>
              <DialogDescription>
                挑一个图标，填上名称就能创建并直接开启会话。
              </DialogDescription>
            </DialogHeader>

            <div className="min-h-0 flex-1 overflow-y-auto pr-1">
              <FieldGroup className="gap-3.5">
                <Field>
                  <FieldLabel>头像图标</FieldLabel>
                  <IconPicker onChange={setIcon} value={icon} />
                </Field>

                <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                  <Field>
                    <FieldLabel htmlFor="new-agent-name">名称</FieldLabel>
                    <Input
                      autoFocus
                      className="h-8 text-xs"
                      id="new-agent-name"
                      onChange={(event) => setName(event.target.value)}
                      placeholder="例如：推文写手"
                      value={name}
                    />
                  </Field>
                  <Field>
                    <FieldLabel htmlFor="new-agent-id">卡片 ID（选填）</FieldLabel>
                    <Input
                      className="h-8 font-mono text-xs"
                      id="new-agent-id"
                      onChange={(event) => setCardId(event.target.value)}
                      placeholder="留空自动生成（小写字母/数字/-）"
                      value={cardId}
                    />
                  </Field>
                </div>

                <Field>
                  <FieldLabel htmlFor="new-agent-desc">简介（选填）</FieldLabel>
                  <Input
                    className="h-8 text-xs"
                    id="new-agent-desc"
                    onChange={(event) => setDescription(event.target.value)}
                    placeholder="一句话说明它擅长什么，会显示在选择卡片上"
                    value={description}
                  />
                </Field>

                <Field>
                  <FieldLabel htmlFor="new-agent-prompt">系统提示词（选填）</FieldLabel>
                  <Textarea
                    className="min-h-[88px] text-xs"
                    id="new-agent-prompt"
                    onChange={(event) => setSystemPrompt(event.target.value)}
                    placeholder="定义它的角色、风格与规则；留空使用默认提示词"
                    rows={3}
                    value={systemPrompt}
                  />
                </Field>

                {error && <FieldError>{error}</FieldError>}
              </FieldGroup>
            </div>

            <DialogFooter className="shrink-0">
              <Button
                disabled={busy}
                onClick={() => {
                  setError(null)
                  setView({ kind: "pick" })
                }}
                size="sm"
                type="button"
                variant="outline"
              >
                返回选卡
              </Button>
              <Button disabled={busy} size="sm" type="submit">
                {busy ? "创建中…" : "创建并开始会话"}
              </Button>
            </DialogFooter>
          </form>
        )}
      </DialogContent>
    </Dialog>
  )
}