// 配对 PIN 弹窗：
// - B 侧（responder）：大号等宽数字展示 6 位 PIN + 倒计时 + 取消配对；
// - A 侧（initiator）：集中列出等着本机输入 PIN 的目标，每台一个 6 位数字输入框。
// 配对会话列表由外层（App 或设备弹窗）每秒轮询后传入，这里只负责展示与提交。

import { useEffect, useState } from "react"
import { ShieldCheckIcon, XIcon } from "@/components/icons"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { cancelPair, confirmDirectPair, submitPairPin } from "@/lib/api"
import type { PairingSession } from "@/lib/types"

const PIN_FONT_FAMILY = '"Geist Mono", ui-monospace, SFMono-Regular, Menlo, monospace'
const COUNT_BADGE_CLASS =
  "h-4.5 rounded-[5px] border-border/70 px-1.5 text-caption font-normal text-muted-foreground"

export type PairPinDialogProps = {
  sessions: PairingSession[]
  onChanged: () => void | Promise<void>
}

/** 本机为 B（responder）且已拿到 PIN：需要弹窗给用户念给对面。 */
export function findDisplaySessions(sessions: PairingSession[]): PairingSession[] {
  return sessions.filter(
    (s) => s.role === "responder" && typeof s.pin === "string" && s.pin.length > 0
  )
}

/** 本机为 A（initiator）且在等本机输 PIN（批量或单台都在这里）。 */
export function isAwaitingLocalPin(session: PairingSession): boolean {
  return (
    session.role !== "responder" &&
    (session.state.includes("awaiting_local_pin") || session.state.includes("awaiting_pin"))
  )
}

export function isAwaitingDirectConfirm(session: PairingSession): boolean {
  return (
    session.role !== "responder" &&
    session.state.includes("awaiting_direct_confirm")
  )
}

export function PairPinDialog({ sessions, onChanged }: PairPinDialogProps) {
  const displays = findDisplaySessions(sessions)
  const open = displays.length > 0

  return (
    <Dialog onOpenChange={() => {}} open={open}>
      <DialogContent
        className="flex flex-col gap-3 sm:max-w-[360px]"
        onEscapeKeyDown={(event) => event.preventDefault()}
        onInteractOutside={(event) => event.preventDefault()}
        showCloseButton={false}
      >
        {displays[0] && (
          <PinDisplay
            key={displays[0].pair_id}
            onChanged={onChanged}
            session={displays[0]}
          />
        )}
      </DialogContent>
    </Dialog>
  )
}

/** B 侧：展示 PIN、倒计时与取消按钮。 */
export function PinDisplay({
  session,
  onChanged,
}: {
  session: PairingSession
  onChanged: () => void | Promise<void>
}) {
  const [remaining, setRemaining] = useState<number>(
    session.expires_in_secs ?? 120
  )
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  // 倒计时只在本地递减；服务端每次轮询会传新的 expires_in_secs 进来重置。
  const initial = session.expires_in_secs
  useEffect(() => {
    if (typeof initial === "number") {
      setRemaining(initial)
    }
  }, [initial, session.pair_id])

  useEffect(() => {
    const timer = window.setInterval(() => {
      setRemaining((value) => (value > 0 ? value - 1 : 0))
    }, 1000)
    return () => window.clearInterval(timer)
  }, [])

  const pin = session.pin ?? ""
  const grouped = pin.length === 6 ? `${pin.slice(0, 3)} ${pin.slice(3, 6)}` : pin

  async function handleCancel() {
    if (busy) return
    setBusy(true)
    setError(null)
    try {
      await cancelPair(session.pair_id)
      await onChanged()
    } catch (err) {
      setError(err instanceof Error ? err.message : "取消失败。")
    } finally {
      setBusy(false)
    }
  }

  return (
    <>
      <DialogHeader>
        <DialogTitle className="flex items-center gap-1.5">
          <ShieldCheckIcon className="size-3.5 text-primary" />
          配对码
        </DialogTitle>
        <DialogDescription>
          {session.peer_name ? `${session.peer_name} 正在请求配对。` : "有设备正在请求配对。"}
          请先核对设备。
        </DialogDescription>
      </DialogHeader>

      <div className="flex flex-col items-center gap-2.5 rounded-lg border border-border/60 bg-muted/40 px-3 py-5">
        <div
          aria-label={`配对码 ${grouped}`}
          className="pl-[0.16em] font-mono text-[clamp(24px,8vw,34px)] leading-none font-semibold tracking-[0.16em] text-foreground tabular-nums select-all"
          style={{ fontFamily: PIN_FONT_FAMILY }}
        >
          {grouped || "------"}
        </div>
        <span className="text-caption text-muted-foreground tabular-nums">
          {Math.max(0, remaining)} 秒后过期
        </span>
      </div>

      {session.error && (
        <p className="text-xs leading-5 text-destructive">{session.error}</p>
      )}
      {error && <p className="text-xs leading-5 text-destructive">{error}</p>}

      <DialogFooter>
        <Button
          className="h-action"
          disabled={busy}
          onClick={() => void handleCancel()}
          size="sm"
          type="button"
          variant="outline"
        >
          <XIcon className="size-3.5" strokeWidth={1.5} />
          {busy ? "取消中…" : "取消配对"}
        </Button>
      </DialogFooter>
    </>
  )
}

/** A 侧：批量输入 PIN 队列 + 直接配对确认按钮。可嵌入设备弹窗。 */
export function PairPinQueue({
  sessions,
  onChanged,
}: {
  sessions: PairingSession[]
  onChanged: () => void | Promise<void>
}) {
  const inputs = sessions.filter(isAwaitingLocalPin)
  const directs = sessions.filter(isAwaitingDirectConfirm)

  if (inputs.length === 0 && directs.length === 0) {
    return null
  }

  return (
    <div className="flex max-h-[25dvh] shrink-0 flex-col gap-1.5 overflow-y-auto">
      <div className="flex h-4 items-center justify-between gap-2">
        <p className="flex items-center gap-1.5 text-xs font-medium leading-4">
          待确认配对
          {inputs.length + directs.length > 0 && (
            <Badge className={COUNT_BADGE_CLASS} variant="outline">
              {inputs.length + directs.length}
            </Badge>
          )}
        </p>
        {inputs.length > 0 && (
          <span className="text-caption text-muted-foreground">填入对方屏幕上的 6 位数字</span>
        )}
      </div>

      <div className="flex flex-col gap-1">
        {directs.map((session) => (
          <DirectConfirmRow
            key={session.pair_id}
            onChanged={onChanged}
            session={session}
          />
        ))}

        {inputs.map((session) => (
          <PinEntryRow
            key={session.pair_id}
            onChanged={onChanged}
            session={session}
          />
        ))}
      </div>
    </div>
  )
}

function DirectConfirmRow({
  session,
  onChanged,
}: {
  session: PairingSession
  onChanged: () => void | Promise<void>
}) {
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  async function handleConfirm() {
    if (busy) return
    setBusy(true)
    setError(null)
    try {
      await confirmDirectPair(session.pair_id)
      await onChanged()
    } catch (err) {
      setError(err instanceof Error ? err.message : "确认失败。")
    } finally {
      setBusy(false)
    }
  }

  async function handleCancel() {
    if (busy) return
    setBusy(true)
    try {
      await cancelPair(session.pair_id)
      await onChanged()
    } catch (err) {
      setError(err instanceof Error ? err.message : "取消失败。")
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="flex flex-col gap-1 rounded-[8px] border border-border/60 bg-card/70 px-2.5 py-2 transition-colors duration-150">
      <div className="flex items-center justify-between gap-2">
        <div className="min-w-0">
          <p className="truncate text-xs font-medium leading-4 text-foreground">
            {session.peer_name || "未知设备"}
          </p>
          <p className="text-caption text-muted-foreground">
            对方开启了免配对码直连
          </p>
        </div>
        <div className="flex shrink-0 items-center gap-1">
          <Button
            className="h-6 rounded-[6px] px-2 text-caption"
            disabled={busy}
            onClick={() => void handleConfirm()}
            size="xs"
            type="button"
            variant="default"
          >
            {busy ? "处理中…" : "确认直连"}
          </Button>
          <Button
            className="h-6 rounded-[6px] px-1.5 text-caption text-muted-foreground"
            disabled={busy}
            onClick={() => void handleCancel()}
            size="xs"
            type="button"
            variant="ghost"
          >
            取消
          </Button>
        </div>
      </div>
      {error && <p className="text-caption text-destructive">{error}</p>}
    </div>
  )
}

function PinEntryRow({
  session,
  onChanged,
}: {
  session: PairingSession
  onChanged: () => void | Promise<void>
}) {
  const [pin, setPin] = useState("")
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  async function submit() {
    if (busy || pin.length !== 6) return
    setBusy(true)
    setError(null)
    try {
      await submitPairPin(session.pair_id, pin)
      setPin("")
      await onChanged()
    } catch (err) {
      setError(err instanceof Error ? err.message : "提交失败。")
    } finally {
      setBusy(false)
    }
  }

  async function handleCancel() {
    if (busy) return
    setBusy(true)
    try {
      await cancelPair(session.pair_id)
      await onChanged()
    } catch (err) {
      setError(err instanceof Error ? err.message : "取消失败。")
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="flex flex-col gap-1 rounded-[8px] border border-border/60 bg-card/70 px-2.5 py-2 transition-colors duration-150">
      <div className="flex items-center gap-2">
        <div className="min-w-0 flex-1">
          <p className="truncate text-xs font-medium leading-4 text-foreground">
            {session.peer_name || "未知设备"}
          </p>
          <p className="truncate font-mono text-caption text-muted-foreground">
            {typeof session.expires_in_secs === "number" &&
              `${Math.max(0, session.expires_in_secs)} 秒后过期`}
          </p>
        </div>
        <Input
          aria-label={`输入 ${session.peer_name || "对端"} 的配对码`}
          autoComplete="off"
          className="h-action w-[104px] shrink-0 px-2 text-center font-mono text-xs tracking-[0.18em] tabular-nums"
          inputMode="numeric"
          maxLength={6}
          onChange={(event) => {
            setPin(event.target.value.replace(/[^0-9]/g, "").slice(0, 6))
          }}
          onFocus={(event) => event.currentTarget.select()}
          onKeyDown={(event) => {
            if (event.key === "Enter") {
              void submit()
            }
          }}
          placeholder="000000"
          style={{ fontFamily: PIN_FONT_FAMILY }}
          value={pin}
        />
        <Button
          className="h-action shrink-0 px-2.5 text-xs"
          disabled={busy || pin.length !== 6}
          onClick={() => void submit()}
          size="sm"
          type="button"
          variant="default"
        >
          {busy ? "提交中…" : "提交"}
        </Button>
        <Button
          aria-label="取消配对"
          className="size-6 shrink-0 rounded-[6px] p-0 text-muted-foreground hover:text-destructive"
          disabled={busy}
          onClick={() => void handleCancel()}
          size="icon-sm"
          title="取消配对"
          type="button"
          variant="ghost"
        >
          <XIcon className="size-3.5" strokeWidth={1.5} />
        </Button>
      </div>
      {session.error && (
        <p className="text-caption text-destructive">{session.error}</p>
      )}
      {error && <p className="text-caption text-destructive">{error}</p>}
    </div>
  )
}
