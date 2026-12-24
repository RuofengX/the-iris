// 设备与配对弹窗：免配对码开关、附近/候选设备（引荐导入、手动地址、一键批量连接）、
// 已配对设备（查看引荐、ACL 编辑与解绑）。PIN 队列与 PIN 展示由 pair-pin-dialog.tsx 负责。

import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import {
  AlertTriangleIcon,
  ChevronRightIcon,
  DownloadIcon,
  LinkIcon,
  RefreshCwIcon,
  RouterIcon,
  UnlinkIcon,
} from "@/components/icons"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Switch } from "@/components/ui/switch"
import { Checkbox } from "@/components/ui/checkbox"
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"
import {
  PairPinQueue,
  isAwaitingDirectConfirm,
  isAwaitingLocalPin,
} from "@/components/pair-pin-dialog"
import {
  batchPair,
  deletePeer,
  getPeerCandidates,
  getPeerDiscovered,
  getPeerReferrals,
  getPeers,
  importReferrals,
  putOpenPairing,
  putPeer,
  startPair,
} from "@/lib/api"
import { cn } from "@/lib/utils"
import { ToolBento } from "@/components/tool-bento"
import type {
  BatchTarget,
  PeerCandidate,
  PeerInfo,
  PairingSession,
  PolicyValue,
  ReferralPeer,
  ToolInfo,
} from "@/lib/types"

export type PeerDialogProps = {
  open: boolean
  onOpenChange: (open: boolean) => void
  /** 本机免配对码开关初值（来自 /api/state 的 peer_open_pairing）。 */
  openPairing: boolean
  onOpenPairingChange: (enabled: boolean) => void
  pairingSessions: PairingSession[]
  onRefreshSessions: () => void | Promise<void>
  onToast: (text: string) => void
  /** 本机工具目录：给「远程会话权限」三态配置用。 */
  tools: ToolInfo[]
}

export function PeerDialog({
  open,
  onOpenChange,
  openPairing,
  onOpenPairingChange,
  pairingSessions,
  onRefreshSessions,
  onToast,
  tools,
}: PeerDialogProps) {
  const [view, setView] = useState<"discover" | "paired">("discover")
  const [peers, setPeers] = useState<PeerInfo[]>([])
  const [candidates, setCandidates] = useState<PeerCandidate[]>([])
  const [loading, setLoading] = useState(false)
  const [manualAddr, setManualAddr] = useState("")
  const [selected, setSelected] = useState<Set<string>>(new Set())
  const [busy, setBusy] = useState<string | null>(null)
  const [confirmOpenPair, setConfirmOpenPair] = useState(false)
  const [confirmBatch, setConfirmBatch] = useState(false)
  const [confirmUnbindId, setConfirmUnbindId] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [importFrom, setImportFrom] = useState<string>("")
  const [expandedPeer, setExpandedPeer] = useState<string | null>(null)
  /** 正在展开「远程会话权限」配置的对端与草稿（保存前不改服务端）。 */
  const [policyPeer, setPolicyPeer] = useState<string | null>(null)
  const [policyDraft, setPolicyDraft] = useState<Record<string, Record<string, PolicyValue>>>({})
  const [referrals, setReferrals] = useState<Record<string, ReferralPeer[]>>({})
  const [aclDraft, setAclDraft] = useState<Record<string, string>>({})

  const refresh = useCallback(async () => {
    setLoading(true)
    const [peerResult, candidateList, discovered] = await Promise.all([
      getPeers(),
      getPeerCandidates(),
      getPeerDiscovered(),
    ])
    setPeers(peerResult.peers ?? [])
    if (typeof peerResult.open_pairing === "boolean") {
      onOpenPairingChange(peerResult.open_pairing)
    }
    // 合并两个来源的候选，按 peer_id 或首个地址去重。
    const merged = new Map<string, PeerCandidate>()
    for (const item of [...candidateList, ...discovered]) {
      const key = candidateKeyOf(item)
      const existing = merged.get(key)
      if (!existing) {
        merged.set(key, { ...item })
        continue
      }
      merged.set(key, {
        ...existing,
        ...item,
        addrs: [...new Set([...(existing.addrs ?? []), ...(item.addrs ?? [])])],
        sources: [
          ...new Set([...(existing.sources ?? []), ...(item.sources ?? [])]),
        ],
        open_pair: existing.open_pair ?? item.open_pair,
      })
    }
    const nextCandidates = [...merged.values()]
    setCandidates(nextCandidates)
    // 刷新后清掉已不存在/已配对的选中项，避免「一键连接所选（N）」数不对。
    const paired = new Set(peerResult.peers.map((peer) => peer.peer_id))
    const validKeys = new Set(nextCandidates
      .filter((c) => !c.already_paired && !c.conflict && !(c.peer_id && paired.has(c.peer_id)))
      .map(candidateKeyOf))
    setSelected((prev) => {
      const next = new Set<string>()
      for (const key of prev) {
        if (validKeys.has(key)) next.add(key)
      }
      return next.size === prev.size ? prev : next
    })
    setLoading(false)
  }, [onOpenPairingChange])

  useEffect(() => {
    if (!open) return
    setError(null)
    void refresh()
    void onRefreshSessions()
  }, [open, refresh, onRefreshSessions])

  // 关闭后不保留上一次的危险操作确认。
  useEffect(() => {
    if (open) return
    setConfirmBatch(false)
    setConfirmOpenPair(false)
    setConfirmUnbindId(null)
  }, [open])

  // 打开且停在发现页时，每 2 秒刷新候选（mDNS 发现会陆续出现）。
  const refreshRef = useRef(refresh)
  refreshRef.current = refresh
  useEffect(() => {
    if (!open || view !== "discover") return
    const timer = window.setInterval(() => void refreshRef.current(), 2000)
    return () => window.clearInterval(timer)
  }, [open, view])

  const pairedIds = useMemo(
    () => new Set(peers.map((p) => p.peer_id)),
    [peers]
  )

  const candidateKey = candidateKeyOf

  const unpairedCandidates = candidates.filter((c) => {
    if (c.peer_id && pairedIds.has(c.peer_id)) return false
    return !c.already_paired
  })

  function toggleSelected(key: string) {
    setSelected((prev) => {
      const next = new Set(prev)
      if (next.has(key)) next.delete(key)
      else next.add(key)
      return next
    })
  }

  async function applyOpenPairing(next: boolean) {
    setBusy("open-pairing")
    setError(null)
    try {
      const res = await putOpenPairing(next)
      onOpenPairingChange(
        typeof res?.open_pairing === "boolean" ? res.open_pairing : next
      )
      setConfirmOpenPair(false)
    } catch (err) {
      setError(err instanceof Error ? err.message : "开关保存失败，请稍后重试。")
    } finally {
      setBusy(null)
    }
  }

  function handleToggleOpenPairing() {
    if (openPairing) {
      void applyOpenPairing(false)
    } else {
      setConfirmOpenPair((prev) => !prev)
    }
  }

  async function handlePairStart(address: string) {
    setBusy("pair-start")
    setError(null)
    try {
      const result = await startPair({ address })
      onToast(
        result.mode === "open"
          ? "请确认是否直接配对"
          : "请输入对方屏幕上的 6 位配对码"
      )
      setManualAddr("")
      await onRefreshSessions()
    } catch (err) {
      setError(err instanceof Error ? err.message : "发起配对失败。")
    } finally {
      setBusy(null)
    }
  }

  async function handlePairCandidate(candidate: PeerCandidate) {
    const address = candidate.base_url ?? candidate.addrs?.[0]
    if (candidate.peer_id) {
      await handlePairStartByPeer(candidate.peer_id, address)
      return
    }
    if (!address) {
      setError("该设备没有可用地址。")
      return
    }
    await handlePairStart(address)
  }

  async function handlePairStartByPeer(peerId: string, address?: string) {
    setBusy("pair-start")
    setError(null)
    try {
      // 优先用 peer_id；若后端只认 address 则回退到地址。
      const result = await startPair(
        address ? { peer_id: peerId, address } : { peer_id: peerId }
      )
      onToast(
        result.mode === "open"
          ? "请确认是否直接配对"
          : "请输入对方屏幕上的 6 位配对码"
      )
      await onRefreshSessions()
    } catch (err) {
      setError(err instanceof Error ? err.message : "发起配对失败。")
    } finally {
      setBusy(null)
    }
  }

  async function handleBatchPair() {
    const targets: BatchTarget[] = unpairedCandidates
      .filter((c) => selected.has(candidateKey(c)))
      .map((c) => ({
        ...(c.peer_id ? { peer_id: c.peer_id } : {}),
        addrs: [...(c.base_url ? [c.base_url] : []), ...(c.addrs ?? [])],
        ...(c.identity_pubkey ? { identity_pubkey: c.identity_pubkey } : {}),
        ...(c.tls_fp ? { tls_fp: c.tls_fp } : {}),
      }))
      .filter((t) => t.addrs.length > 0 || t.peer_id)
    if (targets.length === 0) return
    setConfirmBatch(false)
    setBusy("batch-pair")
    setError(null)
    try {
      await batchPair(targets)
      onToast(`已发起批量配对：${targets.length} 台`)
      setSelected(new Set())
      await onRefreshSessions()
      await refresh()
    } catch (err) {
      setError(err instanceof Error ? err.message : "批量配对失败。")
    } finally {
      setBusy(null)
    }
  }

  async function handleImportAll() {
    setBusy("import-all")
    setError(null)
    try {
      const result = await importReferrals({ from_peer_ids: [], all_paired: true })
      onToast(
        `已同步全部已配对设备的引荐：新增 ${result?.imported ?? 0} 台`
      )
      await refresh()
    } catch (err) {
      setError(err instanceof Error ? err.message : "同步引荐失败。")
    } finally {
      setBusy(null)
    }
  }

  async function handleImportFrom(peerId: string) {
    if (!peerId) return
    setBusy(`import-${peerId}`)
    setError(null)
    try {
      const result = await importReferrals({
        from_peer_ids: [peerId],
        all_paired: false,
      })
      onToast(`已导入引荐：新增 ${result?.imported ?? 0} 台`)
      await refresh()
    } catch (err) {
      setError(err instanceof Error ? err.message : "导入引荐失败。")
    } finally {
      setBusy(null)
    }
  }

  async function handleViewReferrals(peerId: string) {
    setExpandedPeer((prev) => (prev === peerId ? null : peerId))
    if (referrals[peerId]) return
    try {
      const list = await getPeerReferrals(peerId)
      setReferrals((prev) => ({ ...prev, [peerId]: list }))
    } catch (err) {
      setError(err instanceof Error ? err.message : "获取设备列表失败。")
    }
  }

  async function handleUnbind(peer: PeerInfo) {
    setConfirmUnbindId(null)
    setBusy(`unbind-${peer.peer_id}`)
    setError(null)
    try {
      await deletePeer(peer.peer_id)
      onToast(`已解绑：${peer.name}`)
      await refresh()
    } catch (err) {
      setError(err instanceof Error ? err.message : "解绑失败。")
    } finally {
      setBusy(null)
    }
  }

  async function handleSaveAcl(peer: PeerInfo) {
    const raw = aclDraft[peer.peer_id]
    if (raw === undefined) return
    const cards = raw
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean)
    if (cards.length === 0) {
      setError("请输入卡片 ID，或用 * 允许全部共享卡。")
      return
    }
    setBusy(`acl-${peer.peer_id}`)
    setError(null)
    try {
      await putPeer(peer.peer_id, { allowed_cards: cards })
      onToast(`已保存「${peer.name}」的权限`)
      setAclDraft((prev) => {
        const next = { ...prev }
        delete next[peer.peer_id]
        return next
      })
      await refresh()
    } catch (err) {
      setError(err instanceof Error ? err.message : "保存权限失败。")
    } finally {
      setBusy(null)
    }
  }

  async function handleToggleDelegate(peer: PeerInfo) {
    setBusy(`delegate-${peer.peer_id}`)
    setError(null)
    try {
      await putPeer(peer.peer_id, { allow_delegate: !peer.allow_delegate })
      await refresh()
    } catch (err) {
      setError(err instanceof Error ? err.message : "保存失败。")
    } finally {
      setBusy(null)
    }
  }

  /** 展开某台对端的「远程会话权限」配置；首次展开以它已存的 tool_policy 为草稿。 */
  function togglePeerPolicy(peer: PeerInfo) {
    if (policyPeer === peer.peer_id) {
      setPolicyPeer(null)
      return
    }
    setPolicyPeer(peer.peer_id)
    setPolicyDraft((prev) =>
      prev[peer.peer_id] ? prev : { ...prev, [peer.peer_id]: { ...(peer.tool_policy ?? {}) } }
    )
  }

  function setPeerToolPolicy(peer: PeerInfo, tool: string, value: PolicyValue) {
    setPolicyDraft((prev) => ({
      ...prev,
      [peer.peer_id]: { ...(prev[peer.peer_id] ?? peer.tool_policy ?? {}), [tool]: value },
    }))
  }

  function setPeerToolGroupPolicy(peer: PeerInfo, group: string[], value: PolicyValue) {
    setPolicyDraft((prev) => {
      const base = { ...(prev[peer.peer_id] ?? peer.tool_policy ?? {}) }
      for (const tool of group) base[tool] = value
      return { ...prev, [peer.peer_id]: base }
    })
  }

  async function handleSavePeerPolicy(peer: PeerInfo) {
    const draft = policyDraft[peer.peer_id] ?? peer.tool_policy ?? {}
    setBusy(`policy-${peer.peer_id}`)
    setError(null)
    try {
      await putPeer(peer.peer_id, { tool_policy: draft })
      onToast(`已保存「${peer.name}」的远程会话权限`)
      setPolicyPeer(null)
      setPolicyDraft((prev) => {
        const next = { ...prev }
        delete next[peer.peer_id]
        return next
      })
      await refresh()
    } catch (err) {
      setError(err instanceof Error ? err.message : "保存权限失败。")
    } finally {
      setBusy(null)
    }
  }

  const pendingPinCount = pairingSessions.filter(
    (s) => isAwaitingLocalPin(s) || isAwaitingDirectConfirm(s)
  ).length

  const badgeClass =
    "h-4.5 shrink-0 rounded-[5px] border-transparent bg-muted px-1.5 text-caption font-normal leading-4 text-muted-foreground"

  return (
    <Dialog onOpenChange={onOpenChange} open={open}>
      <DialogContent className="flex max-h-[85dvh] flex-col gap-3 sm:max-w-[720px]">
        <DialogHeader className="shrink-0">
          <DialogTitle className="flex items-center gap-1.5">
            <RouterIcon className="size-3.5 text-primary" />
            设备与配对
          </DialogTitle>
          <DialogDescription>
            配对后，双方可按授权使用彼此的共享卡。
          </DialogDescription>
        </DialogHeader>

        {/* 免配对码开关：只有人手动，模型工具改不了。 */}
        <div
          className={cn(
            "flex shrink-0 flex-col gap-1.5 rounded-[10px] border p-3 transition-colors duration-150",
            openPairing
              ? "border-amber-500/25 bg-amber-500/[0.04]"
              : "border-border/70 bg-card/60"
          )}
        >
          <div className="flex items-center justify-between gap-3">
            <div className="flex min-w-0 items-center gap-1.5">
              <span className="text-xs font-medium leading-4 text-foreground">
                允许局域网免码配对
              </span>
              <Badge
                className={cn(
                  badgeClass,
                  openPairing &&
                    "border-amber-500/25 bg-amber-500/[0.06] text-amber-700 dark:text-amber-300"
                )}
                variant="outline"
              >
                {openPairing ? "已开启" : "已关闭"}
              </Badge>
            </div>
            <Switch
              aria-label="允许局域网免码配对"
              checked={openPairing}
              disabled={busy === "open-pairing"}
              onCheckedChange={() => void handleToggleOpenPairing()}
            />
          </div>
          {confirmOpenPair && !openPairing && (
            <div role="alert" className="mt-1 flex flex-col gap-1.5 rounded-[8px] border border-amber-500/20 bg-amber-500/[0.04] px-2.5 py-2">
              <p className="text-caption text-amber-700/90 dark:text-amber-300/90">
                局域网内任何设备都能直接配对。请仅在可信网络中开启，用完后关闭。
              </p>
              <div className="flex items-center justify-end gap-1.5">
                <Button className="h-6 rounded-[6px] px-2 text-caption" onClick={() => setConfirmOpenPair(false)} size="xs" type="button" variant="ghost">取消</Button>
                <Button className="h-6 rounded-[6px] px-2 text-caption" disabled={busy === "open-pairing"} onClick={() => void applyOpenPairing(true)} size="xs" type="button" variant="default">确认开启</Button>
              </div>
            </div>
          )}
          {openPairing && (
            <p className="flex items-center gap-1.5 text-caption text-amber-700/90 dark:text-amber-300/90">
              <AlertTriangleIcon className="size-3 shrink-0" strokeWidth={1.5} />
              局域网内任何设备均可免配对码直连，组网完成后请关闭。
            </p>
          )}
        </div>

        {/* 两段视图切换：紧凑分段按钮组。 */}
        <div className="flex shrink-0 items-center justify-between gap-2">
          <div className="inline-flex items-center gap-0.5 rounded-lg border border-border/60 bg-muted/45 p-0.5">
            <SegButton
              active={view === "discover"}
              onClick={() => setView("discover")}
            >
              发现设备
              {pendingPinCount > 0 && (
                <span className="font-mono text-caption text-foreground">
                  {pendingPinCount}
                </span>
              )}
            </SegButton>
            <SegButton active={view === "paired"} onClick={() => setView("paired")}>
              已配对设备
              {peers.length > 0 && (
                <span className="font-mono text-caption text-muted-foreground">
                  {peers.length}
                </span>
              )}
            </SegButton>
          </div>
          <Button
            aria-label="刷新设备列表"
            className="size-7 rounded-[6px] text-muted-foreground"
            disabled={loading}
            onClick={() => void refresh()}
            size="icon-sm"
            title="刷新"
            type="button"
            variant="ghost"
          >
            <RefreshCwIcon
              className={cn("size-3.5", loading && "animate-spin")}
              strokeWidth={1.5}
            />
          </Button>
        </div>

        {error && (
          <div role="alert" className="iris-error">
            {error}
          </div>
        )}

        <PairPinQueue sessions={pairingSessions} onChanged={onRefreshSessions} />

        <div className="min-h-0 flex-1 overflow-y-auto">
          {view === "discover" ? (
            <div className="flex flex-col gap-3">
              <div className="flex flex-wrap items-center gap-2">
                <Select disabled={!peers.length} onValueChange={setImportFrom} value={importFrom}>
                  <SelectTrigger aria-label="选择引荐设备" className="h-action min-w-28 flex-1 text-xs">
                    <SelectValue placeholder="选择引荐来源" />
                  </SelectTrigger>
                  <SelectContent>
                    {peers.map((peer) => (
                      <SelectItem key={peer.peer_id} value={peer.peer_id}>
                        {peer.name || peer.peer_id.slice(0, 8)}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
                <Button
                  className="h-action shrink-0 px-2 text-xs"
                  disabled={!importFrom || busy === `import-${importFrom}`}
                  onClick={() => void handleImportFrom(importFrom)}
                  size="sm"
                  type="button"
                  variant="outline"
                >
                  <DownloadIcon className="size-3.5" strokeWidth={1.5} />
                  导入引荐
                </Button>
                <Button
                  className="h-action shrink-0 px-2 text-xs"
                  disabled={peers.length === 0 || busy === "import-all"}
                  onClick={() => void handleImportAll()}
                  size="sm"
                  type="button"
                  variant="outline"
                >
                  同步全部引荐
                </Button>
              </div>

              <div className="flex items-center gap-1.5">
                <Input
                  aria-label="手动设备地址"
                  autoComplete="off"
                  className="h-action px-2.5 font-mono text-xs"
                  onChange={(event) => setManualAddr(event.target.value)}
                  onKeyDown={(event) => {
                    if (event.key === "Enter" && manualAddr.trim()) {
                      void handlePairStart(manualAddr.trim())
                    }
                  }}
                  placeholder="192.168.1.23:47620 或 https://host:47620"
                  value={manualAddr}
                />
                <Button
                  className="h-action shrink-0 px-2.5 text-xs"
                  disabled={!manualAddr.trim() || busy === "pair-start"}
                  onClick={() => void handlePairStart(manualAddr.trim())}
                  size="sm"
                  type="button"
                  variant="default"
                >
                  <LinkIcon className="size-3.5" strokeWidth={1.5} />
                  按地址配对
                </Button>
              </div>

              <div className="flex h-action items-center justify-between gap-2">
                <p className="flex items-center gap-1.5 text-xs font-medium leading-4">
                  候选设备
                  <span className="font-mono text-caption font-normal text-muted-foreground">
                    {unpairedCandidates.length}
                  </span>
                </p>
                <Button
                  className="h-action px-2.5 text-xs"
                  disabled={selected.size === 0 || busy === "batch-pair"}
                  onClick={() => setConfirmBatch((v) => !v)}
                  size="sm"
                  type="button"
                  variant="outline"
                >
                  {busy === "batch-pair"
                    ? "发起中…"
                    : `配对所选（${selected.size}）`}
                </Button>
              </div>
              {confirmBatch && selected.size > 0 && (
                <div className="flex flex-col gap-1.5 rounded-[8px] border border-border/60 bg-card/60 px-2.5 py-2">
                  <p className="text-caption text-muted-foreground">
                    将向 {selected.size} 台设备发起配对，预计有 {unpairedCandidates.filter((c) => selected.has(candidateKey(c)) && !c.open_pair).length} 台需要输入配对码。
                  </p>
                  <div className="flex items-center justify-end gap-1.5">
                    <Button className="h-6 rounded-[6px] px-2 text-caption" onClick={() => setConfirmBatch(false)} size="xs" type="button" variant="ghost">取消</Button>
                    <Button className="h-6 rounded-[6px] px-2 text-caption" disabled={busy === "batch-pair"} onClick={() => void handleBatchPair()} size="xs" type="button" variant="default">开始配对</Button>
                  </div>
                </div>
              )}

              {unpairedCandidates.length === 0 ? (
                <div className="flex flex-col items-center justify-center gap-1 rounded-[10px] border border-border/70 bg-card/40 py-8 text-center">
                  <p className="text-xs text-muted-foreground">
                    {loading ? "正在发现附近设备…" : "附近没有发现新的设备"}
                  </p>
                  <p className="text-caption text-muted-foreground">
                    可手动输入地址，或从已配对设备导入引荐
                  </p>
                </div>
              ) : (
                <ul className="divide-y divide-border/60 overflow-hidden rounded-[10px] border border-border/70 bg-card/60">
                  {unpairedCandidates.map((candidate) => {
                    const key = candidateKey(candidate)
                    const checked = selected.has(key)
                    const source = candidateSourceLabel(candidate)
                    const addr =
                      candidate.base_url ?? candidate.addrs?.[0] ?? "无地址"
                    return (
                      <li
                        className={cn(
                          "flex items-center gap-2.5 px-3 py-2 transition-colors duration-150 hover:bg-muted/35",
                          checked && "bg-accent/50"
                        )}
                        key={key}
                      >
                        <Checkbox
                          id={`candidate-${key}`}
                          aria-label={`选择 ${candidate.name}`}
                          checked={checked}
                          disabled={candidate.conflict}
                          onCheckedChange={() => toggleSelected(key)}
                        />
                        <div className="flex min-w-0 flex-1 flex-col gap-0.5">
                          <div className="flex min-w-0 items-center gap-2">
                            <label className="cursor-pointer truncate text-xs font-medium" htmlFor={`candidate-${key}`} title={candidate.name}>
                              {candidate.name}
                            </label>
                            {candidate.peer_id && (
                              <span className="shrink-0 font-mono text-caption text-muted-foreground">
                                {candidate.peer_id.slice(0, 8)}
                              </span>
                            )}
                          </div>
                          <div className="flex min-w-0 items-center gap-1.5 text-caption text-muted-foreground">
                            {source && (
                              <span className="max-w-44 shrink-0 truncate">{source}</span>
                            )}
                            {source && <span className="shrink-0 opacity-50">·</span>}
                            <span className="truncate font-mono text-caption">
                              {addr}
                              {candidate.addrs && candidate.addrs.length > 1
                                ? ` 等 ${candidate.addrs.length} 个地址`
                                : ""}
                            </span>
                          </div>
                        </div>
                        <div className="flex shrink-0 items-center gap-1.5">
                          {candidate.conflict && (
                            <Badge
                              className="h-4 border-destructive/50 px-1 text-caption font-normal text-destructive"
                              variant="outline"
                            >
                              公钥冲突
                            </Badge>
                          )}
                          {candidate.open_pair !== undefined && (
                            <Badge className={badgeClass} variant="outline">
                              {candidate.open_pair ? "免配对码" : "需配对码"}
                            </Badge>
                          )}
                          <Button
                            className="h-6 rounded-[6px] px-2 text-caption"
                            disabled={busy === "pair-start" || candidate.conflict}
                            onClick={() => void handlePairCandidate(candidate)}
                            size="xs"
                            type="button"
                            variant="outline"
                          >
                            配对
                          </Button>
                        </div>
                      </li>
                    )
                  })}
                </ul>
              )}
            </div>
          ) : peers.length === 0 ? (
            <div className="flex items-center justify-center rounded-[10px] border border-border/70 bg-card/40 py-8 text-xs text-muted-foreground">
              {loading ? "正在读取已配对设备…" : "还没有已配对设备"}
            </div>
          ) : (
            <ul className="divide-y divide-border/60 overflow-hidden rounded-[10px] border border-border/70 bg-card/60">
              {peers.map((peer) => {
                const expanded = expandedPeer === peer.peer_id
                const draft =
                  aclDraft[peer.peer_id] ??
                  (peer.allowed_cards?.length
                    ? peer.allowed_cards.join(", ")
                    : "*")
                return (
                  <li className="flex flex-col gap-2.5 p-3" key={peer.peer_id}>
                    <div className="flex items-center justify-between gap-2">
                      <div className="flex min-w-0 flex-col gap-0.5">
                        <div className="flex min-w-0 flex-wrap items-center gap-2">
                          <span className="truncate text-xs font-medium text-foreground">
                            {peer.name || "未命名设备"}
                          </span>
                          <span className="shrink-0 font-mono text-caption text-muted-foreground">
                            {peer.peer_id.slice(0, 8)}
                          </span>
                          <span className="flex shrink-0 items-center gap-1 text-caption text-muted-foreground">
                            <span
                              className={cn(
                                "size-1.5 rounded-full",
                                peer.online === false
                                  ? "bg-muted-foreground/40"
                                  : "bg-primary"
                              )}
                            />
                            {peer.online === false ? "离线" : "在线"}
                          </span>
                        </div>
                        <span className="truncate font-mono text-caption text-muted-foreground">
                          {peer.base_url ?? peer.addrs?.[0] ?? "无地址"}
                        </span>
                      </div>
                      <div className="flex shrink-0 items-center gap-1">
                        <Button
                          aria-expanded={expanded}
                          aria-label={`查看 ${peer.name} 的设备列表`}
                          className="h-6 rounded-[6px] px-2 text-caption"
                          onClick={() => void handleViewReferrals(peer.peer_id)}
                          size="xs"
                          type="button"
                          variant="outline"
                        >
                          <ChevronRightIcon
                            className={cn(
                              "size-3 transition-transform duration-150",
                              expanded && "rotate-90"
                            )}
                            strokeWidth={1.5}
                          />
                          设备列表
                        </Button>
                        {confirmUnbindId === peer.peer_id ? (
                          <>
                            <Button
                              className="h-6 rounded-[6px] px-2 text-caption"
                              disabled={busy === `unbind-${peer.peer_id}`}
                              onClick={() => void handleUnbind(peer)}
                              size="xs"
                              type="button"
                              variant="destructive"
                            >
                              确认解绑
                            </Button>
                            <Button
                              className="h-6 rounded-[6px] px-2 text-caption"
                              onClick={() => setConfirmUnbindId(null)}
                              size="xs"
                              type="button"
                              variant="ghost"
                            >
                              取消
                            </Button>
                          </>
                        ) : (
                          <Button
                            aria-label={`解绑 ${peer.name}`}
                            className="size-6 rounded-[6px] p-0 text-muted-foreground hover:text-destructive"
                            disabled={busy === `unbind-${peer.peer_id}`}
                            onClick={() => setConfirmUnbindId(peer.peer_id)}
                            size="icon-sm"
                            title="解绑"
                            type="button"
                            variant="ghost"
                          >
                            <UnlinkIcon className="size-3.5" strokeWidth={1.5} />
                          </Button>
                        )}
                      </div>
                    </div>

                    <div className="flex flex-wrap items-center gap-1.5">
                      <span
                        className="shrink-0 text-caption text-muted-foreground"
                        title="逗号分隔，* 表示全部共享卡"
                      >
                        允许卡片
                      </span>
                      <Select
                        onValueChange={(preset) => {
                          if (preset === "all") {
                            setAclDraft((prev) => ({ ...prev, [peer.peer_id]: "*" }))
                          } else if (preset === "iris") {
                            setAclDraft((prev) => ({ ...prev, [peer.peer_id]: "iris" }))
                          } else {
                            setAclDraft((prev) => ({ ...prev, [peer.peer_id]: "" }))
                          }
                        }}
                        value={draft.trim() === "*" ? "all" : draft.trim() === "iris" ? "iris" : "custom"}
                      >
                        <SelectTrigger aria-label={`${peer.name} 权限预设`} className="h-action w-[126px] shrink-0 text-xs">
                          <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                          <SelectItem value="all">全部共享卡</SelectItem>
                          <SelectItem value="iris">仅 iris 主卡</SelectItem>
                          <SelectItem value="custom">自定义列表</SelectItem>
                        </SelectContent>
                      </Select>
                      <Input
                        placeholder="卡片 ID，用逗号分隔"
                        aria-label={`${peer.name} 允许卡片`}
                        autoComplete="off"
                        className="h-action min-w-[100px] flex-1 px-2 font-mono text-xs"
                        onChange={(event) =>
                          setAclDraft((prev) => ({
                            ...prev,
                            [peer.peer_id]: event.target.value,
                          }))
                        }
                        value={draft}
                      />
                      <Button
                        className="h-action px-3 text-xs"
                        disabled={
                          busy === `acl-${peer.peer_id}` ||
                          aclDraft[peer.peer_id] === undefined
                        }
                        onClick={() => void handleSaveAcl(peer)}
                        size="sm"
                        type="button"
                        variant="outline"
                      >
                        保存
                      </Button>
                    </div>
                    <div className="flex items-center justify-between gap-2 text-caption">
                      <div className="flex items-center gap-1.5">
                        <Checkbox
                          checked={Boolean(peer.allow_delegate)}
                          disabled={busy === `delegate-${peer.peer_id}`}
                          id={`delegate-${peer.peer_id}`}
                          onCheckedChange={() => void handleToggleDelegate(peer)}
                        />
                        <label className="cursor-pointer leading-4" htmlFor={`delegate-${peer.peer_id}`}>
                          允许委派给其他智能体
                        </label>
                      </div>
                      <Button
                        aria-expanded={policyPeer === peer.peer_id}
                        className="h-6 rounded-[6px] px-2 text-caption"
                        onClick={() => togglePeerPolicy(peer)}
                        size="xs"
                        type="button"
                        variant="outline"
                      >
                        <ChevronRightIcon
                          className={cn(
                            "size-3 transition-transform duration-150",
                            policyPeer === peer.peer_id && "rotate-90"
                          )}
                          strokeWidth={1.5}
                        />
                        会话权限
                      </Button>
                    </div>

                    {policyPeer === peer.peer_id && (
                      <div className="flex flex-col gap-2 border-t border-border/60 pt-2.5">
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <p className="text-caption text-muted-foreground">默认关闭。选「审查」后，执行前需经你批准。</p>
                          <div className="flex items-center justify-end gap-1.5">
                            <Button
                              className="h-6 rounded-[6px] px-2 text-caption"
                              onClick={() => {
                                setPolicyPeer(null)
                                setPolicyDraft((prev) => {
                                  const next = { ...prev }
                                  delete next[peer.peer_id]
                                  return next
                                })
                              }}
                              size="xs"
                              type="button"
                              variant="ghost"
                            >
                              取消
                            </Button>
                            <Button
                              className="h-6 rounded-[6px] px-2 text-caption"
                              disabled={busy === `policy-${peer.peer_id}`}
                              onClick={() => void handleSavePeerPolicy(peer)}
                              size="xs"
                              type="button"
                              variant="default"
                            >
                              {busy === `policy-${peer.peer_id}` ? "保存中…" : "保存会话权限"}
                            </Button>
                          </div>
                        </div>
                        <div className="max-h-[min(34dvh,300px)] overflow-y-auto rounded-[8px] border border-border/60 bg-card/80">
                          <ToolBento
                            fallback="off"
                            onChangeGroup={(list, value) => setPeerToolGroupPolicy(peer, list, value)}
                            onChangeTool={(tool, value) => setPeerToolPolicy(peer, tool, value)}
                            policy={policyDraft[peer.peer_id] ?? peer.tool_policy ?? {}}
                            tools={tools}
                          />
                        </div>
                      </div>
                    )}

                    {expanded && (
                      <div className="flex flex-col gap-2 border-t border-border/60 pt-2.5">
                        {(referrals[peer.peer_id] ?? []).length === 0 ? (
                          <p className="text-caption text-muted-foreground">
                            对方没有分享其他设备，或暂未拉取到
                          </p>
                        ) : (
                          <>
                            <div className="flex items-center justify-between">
                              <span className="text-caption text-muted-foreground">
                                该设备引荐的其他设备
                              </span>
                              <Button
                                className="h-6 rounded-[6px] px-2 text-caption"
                                onClick={() => void handleImportFrom(peer.peer_id)}
                                size="xs"
                                type="button"
                                variant="outline"
                              >
                                一键导入
                              </Button>
                            </div>
                            <ul className="flex flex-col gap-1">
                              {(referrals[peer.peer_id] ?? []).map((ref) => (
                                <li
                                  className="flex items-center justify-between gap-2 text-caption"
                                  key={ref.peer_id}
                                >
                                  <span className="min-w-0 truncate text-foreground">
                                    {ref.name || ref.peer_id.slice(0, 8)}
                                  </span>
                                  <span className="shrink-0 font-mono text-caption text-muted-foreground">
                                    {ref.base_url ?? ref.addrs?.[0] ?? ""}
                                  </span>
                                </li>
                              ))}
                            </ul>
                          </>
                        )}
                      </div>
                    )}
                  </li>
                )
              })}
            </ul>
          )}
        </div>
      </DialogContent>
    </Dialog>
  )
}

/** 候选的唯一键：优先 peer_id，其次地址，最后名称。 */
function candidateKeyOf(c: PeerCandidate): string {
  return c.peer_id ?? c.base_url ?? c.addrs?.[0] ?? c.name
}

function SegButton({
  active,
  onClick,
  children,
}: {
  active: boolean
  onClick: () => void
  children: React.ReactNode
}) {
  return (
    <Button
      aria-pressed={active}
      className={cn(
        "h-7 items-center rounded-[6px] px-2.5 text-xs font-normal leading-4 transition-[color,background-color,box-shadow] duration-150",
        active
          ? "bg-card font-medium text-primary shadow-[inset_0_0_0_1px_var(--border)] hover:bg-card"
          : "text-muted-foreground hover:text-foreground"
      )}
      onClick={onClick}
      size="xs"
      type="button"
      variant="ghost"
    >
      {children}
    </Button>
  )
}

function candidateSourceLabel(candidate: PeerCandidate): string {
  const sources = new Set(candidate.sources ?? [])
  if (candidate.source) sources.add(candidate.source)
  if (sources.size === 0 && candidate.source_peer_id) {
    sources.add(`peer:${candidate.source_peer_id.slice(0, 6)}`)
  }
  const labels: string[] = []
  for (const source of sources) {
    if (source === "mdns" || source.toLowerCase().includes("mdns")) {
      labels.push("附近")
    } else if (source === "manual") {
      labels.push("手动添加")
    } else if (source.startsWith("peer:")) {
      labels.push(`由 ${candidate.source_peer_name ?? source.slice(5, 11)} 引荐`)
    } else if (source === "referral") {
      labels.push(
        `由 ${candidate.source_peer_name ?? candidate.source_peer_id?.slice(0, 6) ?? "对端"} 引荐`
      )
    } else {
      labels.push(source)
    }
  }
  if (labels.length === 0 && candidate.source_peer_name) {
    labels.push(`由 ${candidate.source_peer_name} 引荐`)
  }
  return labels.join(" · ")
}
