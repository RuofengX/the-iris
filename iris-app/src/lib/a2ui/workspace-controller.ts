// 主工作区状态机控制器与纯决策函数（契约 12.1.4 第 5 点、12.1.5、12.1.6 换肤流程）。
// 只通过 RendererState 接收消息（rs.apply），绝不绕过它直接调 mp.processMessages。

import { RendererState } from "@a2ui/agent"
import type { MessageProcessor, SurfaceModel } from "@a2ui/web_core"
import type { AgentToRendererMessage } from "@a2ui/web_core/v1_0"

import {
  UiApiError,
  commitUiWorkspaceMessages,
  getUiWorkspace,
  subscribeUiWorkspaceEvents,
  type UiWorkspaceSnapshot,
  type UiWorkspaceSseEvent,
} from "./api.ts"
import { executeWorkspaceAction } from "./actions.ts"
import { buildDefaultWorkspaceSnapshot } from "./catalog.ts"
import { createA2uiMessageProcessor, irisReactCatalog } from "./catalog-react.ts"
import type { WorkspaceWindowContextValue } from "./context.ts"
import { syncUiStateFromServer } from "./ui-mode-store.ts"
import type { A2uiStyle, UiMode } from "./types.ts"

export const MAIN_SURFACE_ID = "main"
export const DEFAULT_BROWSER_COMPONENT_ID = "iris_browser"

function isPlainRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
}

export function errorSummary(err: unknown): string {
  if (err instanceof Error && err.message) return err.message
  return typeof err === "string" && err ? err : "未知错误"
}

/** 识别 409 revision_conflict（UiApiError 或普通对象）。 */
export function isRevisionConflictError(err: unknown): boolean {
  if (err instanceof UiApiError) {
    return err.code === "revision_conflict"
  }
  if (isPlainRecord(err)) {
    if (err.code === "revision_conflict" || err.error === "revision_conflict") return true
    return err.status === 409 && typeof err.message === "string" && err.message.includes("revision_conflict")
  }
  return false
}

/** 识别撤销栈为空的 nothing_to_undo。 */
export function isNothingToUndoError(err: unknown): boolean {
  if (err instanceof UiApiError) {
    return err.code === "nothing_to_undo" || (err.status === 409 && err.message.includes("nothing_to_undo"))
  }
  if (isPlainRecord(err)) {
    return err.code === "nothing_to_undo" || err.error === "nothing_to_undo"
  }
  return false
}

export type WorkspaceBatchDecision = "apply" | "ignore" | "reload"

/**
 * 单批 SSE workspace 事件连续性判定：
 * - revision <= 本地 revision：旧重复/已覆盖事件，忽略；
 * - base_revision === 本地 revision 且 revision > base_revision：连续增量，直接应用；
 * - 其余（跳号 base_revision > 本地、乱序重叠 base_revision < 本地 < revision、字段缺失等）：重新拉全量快照。
 */
export function decideWorkspaceBatch(
  currentRevision: number | null,
  event: { base_revision?: number; revision?: number }
): WorkspaceBatchDecision {
  const base = event.base_revision
  const rev = event.revision
  if (
    typeof rev !== "number" || !Number.isFinite(rev) ||
    typeof base !== "number" || !Number.isFinite(base)
  ) {
    return "reload"
  }
  if (currentRevision === null) return "reload"
  if (rev <= currentRevision) return "ignore"
  if (base === currentRevision && rev > base) return "apply"
  return "reload"
}

export type WorkspaceDrainPlan = {
  batches: UiWorkspaceSseEvent[]
  nextRevision: number | null
  needReload: boolean
}

/**
 * 挂载/重连前缓存的事件批次对齐计划：按 revision 排序后依次检查连续性，
 * 已包含在当前 revision 内的旧事件直接丢弃；一旦遇到跳号即停止并标记 needReload。
 */
export function drainBufferedWorkspaceEvents(
  currentRevision: number | null,
  events: readonly UiWorkspaceSseEvent[]
): WorkspaceDrainPlan {
  const sorted = [...events].sort((a, b) => {
    const ra = typeof a.revision === "number" && Number.isFinite(a.revision) ? a.revision : Number.POSITIVE_INFINITY
    const rb = typeof b.revision === "number" && Number.isFinite(b.revision) ? b.revision : Number.POSITIVE_INFINITY
    return ra - rb
  })
  const batches: UiWorkspaceSseEvent[] = []
  let rev = currentRevision
  for (const ev of sorted) {
    const decision = decideWorkspaceBatch(rev, ev)
    if (decision === "ignore") continue
    if (decision === "apply" && rev !== null) {
      batches.push(ev)
      rev = ev.revision ?? rev
      continue
    }
    return { batches, nextRevision: rev, needReload: true }
  }
  return { batches, nextRevision: rev, needReload: false }
}

/** 从 SSE 事件提取需同步到共享 ui-mode-store 的一级/二级主题字段（兼容 hello 的 a2ui_style 与 style）。 */
export function uiStateSyncFromSseEvent(ev: UiWorkspaceSseEvent): { mode?: UiMode; style?: A2uiStyle; experimental?: boolean } {
  if (ev.type === "hello") {
    return { mode: ev.mode, style: ev.a2ui_style ?? ev.style }
  }
  if (ev.type === "mode") {
    return { mode: ev.mode }
  }
  if (ev.type === "ui_style") {
    return { style: ev.style ?? ev.a2ui_style }
  }
  if (ev.type === "ui_experimental") {
    return { experimental: ev.experimental }
  }
  return {}
}

/** SSE hello 携带的 revision 与本地已对齐 revision 不一致时是否需要拉快照（首次快照未落地前由首拉负责）。 */
export function helloNeedsSnapshotReload(ev: UiWorkspaceSseEvent, localRevision: number | null): boolean {
  return (
    ev.type === "hello" &&
    typeof ev.revision === "number" &&
    localRevision !== null &&
    ev.revision !== localRevision
  )
}

/**
 * 换肤重放消息序列：宿主持久化工作区消息 + 可选的本地 dataModel 根覆盖消息。
 * 持久化序列为空或缺少 main 的 createSurface 时先用默认快照兜底创建本地 main。
 */
export function buildSkinSwitchReplayMessages(
  persistedMessages: readonly AgentToRendererMessage[],
  dataModelSnapshot?: unknown
): AgentToRendererMessage[] {
  const hasMainCreate = persistedMessages.some(
    (msg) =>
      (msg as { createSurface?: { surfaceId?: unknown } } | null)?.createSurface?.surfaceId === MAIN_SURFACE_ID
  )
  const out: AgentToRendererMessage[] = [
    ...(hasMainCreate ? [] : buildDefaultWorkspaceSnapshot()),
    ...persistedMessages,
  ]
  if (isPlainRecord(dataModelSnapshot)) {
    out.push({
      version: "1.0",
      updateDataModel: { surfaceId: MAIN_SURFACE_ID, path: "/", value: dataModelSnapshot },
    } as AgentToRendererMessage)
  }
  return out
}

/** 从 SurfaceModel 读取最新 dataModel 根快照（含用户本地未落库输入），读不到时返回 undefined。 */
export function readSurfaceDataModelSnapshot(
  surface: SurfaceModel | undefined
): Record<string, unknown> | undefined {
  if (!surface) return undefined
  try {
    const raw = surface.dataModel.get("/") as unknown
    if (!isPlainRecord(raw)) return undefined
    try {
      return structuredClone(raw)
    } catch {
      return JSON.parse(JSON.stringify(raw)) as Record<string, unknown>
    }
  } catch {
    return undefined
  }
}

/** 供树操作纯函数使用的扁平组件记录。 */
export type PlainComponent = { id: string; component: string; [key: string]: unknown }

function childIdsOf(comp: PlainComponent): string[] {
  const ids: string[] = []
  if (Array.isArray(comp.children)) {
    for (const item of comp.children) {
      if (typeof item === "string" && item.length > 0) ids.push(item)
    }
  }
  if (typeof comp.child === "string" && comp.child.length > 0) {
    ids.push(comp.child)
  }
  return ids
}

function reachableIds(components: readonly PlainComponent[]): Set<string> {
  const byId = new Map(components.map((c) => [c.id, c]))
  const seen = new Set<string>()
  if (!byId.has("root")) return seen
  const queue = ["root"]
  while (queue.length > 0) {
    const id = queue.shift()!
    if (seen.has(id)) continue
    seen.add(id)
    const comp = byId.get(id)
    if (!comp) continue
    for (const next of childIdsOf(comp)) {
      if (!seen.has(next)) queue.push(next)
    }
  }
  return seen
}

/**
 * 计算向 main 树插入（present=true）或隐藏（present=false）BrowserView 的 updateComponents 组件列表。
 * 返回 null 表示当前状态已满足要求，无需提交（避免空提交抬高 revision）。
 * 隐藏时只重写引用它的父容器 children 数组（协议无 deleteComponent，孤儿组件由协议允许保留）。
 */
export function buildBrowserComponentsUpdate(
  components: readonly PlainComponent[],
  opts: { present: boolean; instanceId?: string }
): PlainComponent[] | null {
  const byId = new Map(components.map((c) => [c.id, c]))
  const browserIds = new Set(
    components.filter((c) => c.component === "BrowserView").map((c) => c.id)
  )
  const reachable = reachableIds(components)
  const reachableBrowsers = [...browserIds].filter((id) => reachable.has(id))

  if (!opts.present) {
    if (reachableBrowsers.length === 0) return null
    const updates: PlainComponent[] = []
    for (const comp of components) {
      if (!Array.isArray(comp.children)) continue
      const nextChildren = comp.children.filter(
        (item) => !(typeof item === "string" && browserIds.has(item))
      )
      if (nextChildren.length !== comp.children.length) {
        updates.push({ ...comp, children: nextChildren })
      }
    }
    return updates.length > 0 ? updates : null
  }

  const instanceId =
    typeof opts.instanceId === "string" && opts.instanceId.length > 0 ? opts.instanceId : undefined
  if (reachableBrowsers.length > 0) {
    if (!instanceId) return null
    const already = reachableBrowsers.some(
      (id) => byId.get(id)?.instanceId === instanceId
    )
    if (already) return null
    return [
      {
        id: reachableBrowsers[0],
        component: "BrowserView",
        instanceId,
      },
    ]
  }

  const browserId =
    components.find((c) => c.component === "BrowserView")?.id ?? DEFAULT_BROWSER_COMPONENT_ID
  const browserComp: PlainComponent = {
    component: "BrowserView",
    ...(instanceId ? { instanceId } : {}),
    id: browserId,
  }

  // 优先挂到 root（或第一个 children 为静态数组的可达 Row/Column/List/Split）。
  const layoutTypes = new Set(["Row", "Column", "List", "Split"])
  const queue = ["root"]
  const visited = new Set<string>()
  let targetParent: PlainComponent | undefined
  while (queue.length > 0 && !targetParent) {
    const id = queue.shift()!
    if (visited.has(id)) continue
    visited.add(id)
    const comp = byId.get(id)
    if (!comp) continue
    if (
      layoutTypes.has(comp.component) &&
      Array.isArray(comp.children) &&
      comp.children.every((item) => typeof item === "string")
    ) {
      targetParent = comp
      break
    }
    queue.push(...childIdsOf(comp))
  }

  if (targetParent) {
    const prevChildren = targetParent.children as string[]
    const nextChildren = prevChildren.includes(browserId)
      ? prevChildren
      : [...prevChildren, browserId]
    return [
      { ...targetParent, children: nextChildren },
      browserComp,
    ]
  }

  // 回退：root 是 Card 等单子节点容器时，用一个 Column 包一层放原 child 与 BrowserView。
  for (const comp of components) {
    if (!reachable.has(comp.id)) continue
    if (typeof comp.child === "string" && comp.child.length > 0) {
      const oldChild = comp.child
      const colId = byId.has("iris_browser_col") ? `${DEFAULT_BROWSER_COMPONENT_ID}_col` : "iris_browser_col"
      const wrapper: PlainComponent = {
        id: colId,
        component: "Column",
        children: prevUnique([oldChild, browserId]),
      }
      return [
        { ...comp, child: colId },
        wrapper,
        browserComp,
      ]
    }
  }
  return null
}

function prevUnique(items: string[]): string[] {
  return [...new Set(items)]
}

function readPlainComponents(surface: SurfaceModel | undefined): PlainComponent[] {
  if (!surface) return []
  const out: PlainComponent[] = []
  for (const cm of surface.componentsModel.getAll().values()) {
    out.push({ ...cm.properties, id: cm.id, component: cm.type })
  }
  return out
}

function hasReachableBrowser(surface: SurfaceModel | undefined): boolean {
  if (!surface) return false
  return buildBrowserComponentsUpdate(readPlainComponents(surface), { present: false }) !== null
}

export type WorkspaceControllerSnapshot = {
  revision: number | null
  style: A2uiStyle
  /** 当前 mp/rs 内 main 对应的 SurfaceModel（不存在时为 undefined）。 */
  surface: SurfaceModel | undefined
  loading: boolean
  /** 前端用户操作通道正在提交本地变更（插入/隐藏侧栏或浏览器等）。 */
  updating: boolean
  error: string | null
  hasBrowserView: boolean
  hasSidebarView: boolean
  epoch: number
}

/** 默认未装修的 main 骨架里是否包含可达 SidebarView。 */
export function hasReachableSidebar(components: readonly PlainComponent[]): boolean {
  return buildSidebarComponentsUpdate(components, { present: false }) !== null
}

function hasReachableSidebarSurface(surface: SurfaceModel | undefined): boolean {
  if (!surface) return false
  return hasReachableSidebar(readPlainComponents(surface))
}

/**
 * 计算向 main 树插入（present=true）或隐藏（present=false）SidebarView 的 updateComponents 组件列表。
 * 返回 null 表示当前状态已满足要求（幂等，避免空提交抬高 revision）。
 * 插入位置优先放在根 Row/Column 的最前面（画板左侧）。
 */
export function buildSidebarComponentsUpdate(
  components: readonly PlainComponent[],
  opts: { present: boolean; width?: number }
): PlainComponent[] | null {
  const reachable = reachableIds(components)
  const byId = new Map(components.map((c) => [c.id, c]))
  const sidebarIds = new Set(
    components.filter((c) => c.component === "SidebarView").map((c) => c.id)
  )
  const reachableSidebars = [...sidebarIds].filter((id) => reachable.has(id))

  if (!opts.present) {
    if (reachableSidebars.length === 0) return null
    const updates: PlainComponent[] = []
    for (const comp of components) {
      if (!Array.isArray(comp.children)) continue
      const nextChildren = comp.children.filter(
        (item) => !(typeof item === "string" && sidebarIds.has(item))
      )
      if (nextChildren.length !== comp.children.length) {
        updates.push({ ...comp, children: nextChildren })
      }
    }
    return updates.length > 0 ? updates : null
  }

  if (reachableSidebars.length > 0) {
    if (opts.width === undefined) return null
    const targetId = reachableSidebars[0]
    if (byId.get(targetId)?.width === opts.width) return null
    return [{ ...byId.get(targetId)!, width: opts.width }]
  }

  const root = byId.get("root")
  if (!root) return null
  const id = "sidebar"
  const sidebarNode: PlainComponent = { id, component: "SidebarView" }
  if (typeof opts.width === "number") sidebarNode.width = opts.width

  if (Array.isArray(root.children) && (root.component === "Row" || root.component === "Column")) {
    return [
      sidebarNode,
      { ...root, children: [id, ...(root.children as string[]).filter((c) => c !== id)] },
    ]
  }

  // root 根为非 Row/Column 容器时，不强行改写 root 身份；交给模型用 ui_update 显式包裹排版。
  return null
}

/** 手动触发「装修」时发给模型的用户可见消息（绝不静默走隐藏工具）。 */
export const DECORATE_UI_PROMPT = [
  "【界面装修请求】请对当前 A2UI 主画布（main）做一次风格统一装修。",
  "要求：",
  "1. 先用 `ui_get` 查看当前 main 组件树，再用 `ui_update` 提交更新（surfaceId 固定为 main）。",
  "2. 保持默认画板三大区域完整且可达：左侧会话栏 `SidebarView`、对话消息流 `MessageStreamView`（或旧别名 `ConversationView`）和输入框 `ComposerView`（至少各保留一个，禁止删掉 ComposerView 或消息流）。",
  "3. 标题栏不在画板中，不要也不能修改它；只调整画板内组件的排列组合、分栏比例与内容（例如用 Row/Split/Card/Tabs 包裹，为侧栏或对话区添加 StatGroup、StepList、Badge、说明 Text 或常用操作 Button 等配套卡片，或为 MessageStreamView 选择更合适的 layout）。",
  "4. 严禁传 className/style/color 等任何样式属性，配色与圆角由当前二级 A2UI 风格自动决定。装修完成后简要告诉我你做了什么。",
].join("\n")

/**
 * 主窗口工作区控制器：持有一份 mp_workspace / rs_workspace / revision / 持久化消息缓存，
 * 管理单条工作区 SSE 连接（引用计数 acquire/release 启停），并通过 useSyncExternalStore 驱动 React。
 */
export class WorkspaceController {
  private mp: MessageProcessor | null = null
  private rs: RendererState | null = null
  private currentStyle: A2uiStyle = "iris"
  private revision: number | null = null
  private persistedMessages: AgentToRendererMessage[] = []
  private windowContext: WorkspaceWindowContextValue | null = null

  private refCount = 0
  private generation = 0
  private stopSse: (() => void) | null = null
  private initialLoadDone = false
  private eventBuffer: UiWorkspaceSseEvent[] = []
  private reloadInFlight: Promise<void> | null = null
  private reloadAgain = false

  private listeners = new Set<() => void>()
  private snapshot: WorkspaceControllerSnapshot

  constructor(initialStyle: A2uiStyle = "iris") {
    this.currentStyle = initialStyle
    this.snapshot = {
      revision: null,
      style: this.currentStyle,
      surface: undefined,
      loading: false,
      updating: false,
      error: null,
      hasBrowserView: false,
      hasSidebarView: false,
      epoch: 0,
    }
  }

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener)
    return () => {
      this.listeners.delete(listener)
    }
  }

  getSnapshot = (): WorkspaceControllerSnapshot => this.snapshot

  private emit(partial: Partial<WorkspaceControllerSnapshot>) {
    this.snapshot = { ...this.snapshot, ...partial }
    for (const fn of this.listeners) fn()
  }

  /** 引用计数启动：0→1 时先订阅 SSE 缓存事件、再拉全量快照对齐。 */
  acquire(): () => void {
    this.refCount += 1
    if (this.refCount === 1) {
      this.start()
    }
    let released = false
    return () => {
      if (released) return
      released = true
      this.refCount = Math.max(0, this.refCount - 1)
      if (this.refCount === 0) this.stop()
    }
  }

  private handlers = {
    onAction: (event: Parameters<typeof executeWorkspaceAction>[0]) => {
      executeWorkspaceAction(event, this.windowContext, {
        onError: (message) => this.emit({ error: message }),
      })
    },
    onError: (message: string) => {
      this.emit({ error: message })
    },
  }

  private createEngine(style: A2uiStyle): { mp: MessageProcessor; rs: RendererState } {
    const mp = createA2uiMessageProcessor(irisReactCatalog(style), this.handlers)
    const rs = RendererState.of(mp)
    return { mp, rs }
  }

  private ensureEngine() {
    if (this.mp && this.rs) return
    const { mp, rs } = this.createEngine(this.currentStyle)
    this.mp = mp
    this.rs = rs
    if (!rs.getSurface(MAIN_SURFACE_ID)) {
      try {
        rs.apply(buildDefaultWorkspaceSnapshot())
      } catch {
        // 首次默认兜底失败不阻断后续服务端快照覆盖。
      }
    }
    this.emit({ surface: rs.getSurface(MAIN_SURFACE_ID), style: this.currentStyle })
  }

  private start() {
    const gen = ++this.generation
    this.initialLoadDone = false
    this.eventBuffer = []
    this.ensureEngine()

    // 契约 12.1.4：先订阅 SSE（未对齐前缓存 workspace 批次），再拉全量快照。
    this.stopSse = subscribeUiWorkspaceEvents({
      onEvent: (ev) => {
        if (gen !== this.generation) return
        this.handleSseEvent(ev)
      },
      onReconnect: () => {
        if (gen !== this.generation) return
        this.requestReload()
      },
    })
    void this.refreshSnapshot(gen)
  }

  private stop() {
    this.generation += 1
    this.stopSse?.()
    this.stopSse = null
    this.initialLoadDone = false
    this.eventBuffer = []
    this.reloadInFlight = null
    this.reloadAgain = false
    this.mp?.dispose()
    this.mp = null
    this.rs = null
    this.revision = null
    this.persistedMessages = []
    this.emit({
      revision: null,
      surface: undefined,
      loading: false,
      error: null,
      hasBrowserView: false,
      hasSidebarView: false,
      epoch: this.snapshot.epoch + 1,
    })
  }

  setWindowContext(ctx: WorkspaceWindowContextValue | null) {
    this.windowContext = ctx
  }

  clearError() {
    if (this.snapshot.error !== null) this.emit({ error: null })
  }

  reportError(err: unknown, prefix?: string) {
    const summary = errorSummary(err)
    this.emit({ error: prefix ? `${prefix}：${summary}` : summary })
  }

  handleSseEvent(ev: UiWorkspaceSseEvent) {
    if (ev.type === "hello" || ev.type === "mode" || ev.type === "ui_style" || ev.type === "ui_experimental") {
      const sync = uiStateSyncFromSseEvent(ev)
      syncUiStateFromServer(sync)
      if (ev.type === "hello" && this.initialLoadDone && helloNeedsSnapshotReload(ev, this.revision)) {
        this.requestReload()
      }
      return
    }
    if (ev.type !== "workspace") return

    if (!this.initialLoadDone || this.reloadInFlight !== null) {
      this.eventBuffer.push(ev)
      return
    }

    const decision = decideWorkspaceBatch(this.revision, ev)
    if (decision === "ignore") return
    if (decision === "reload") {
      this.eventBuffer.push(ev)
      this.requestReload()
      return
    }
    this.applyIncrementalBatch(ev)
  }

  private applyIncrementalBatch(ev: UiWorkspaceSseEvent): boolean {
    const messages = Array.isArray(ev.messages) ? ev.messages : []
    if (!this.rs || this.revision === null) return false
    try {
      this.rs.apply(messages)
      this.persistedMessages = [...this.persistedMessages, ...messages]
      this.revision = ev.revision ?? this.revision
      this.emit({
        revision: this.revision,
        surface: this.rs.getSurface(MAIN_SURFACE_ID),
        hasBrowserView: hasReachableBrowser(this.rs.getSurface(MAIN_SURFACE_ID)),
        hasSidebarView: hasReachableSidebarSurface(this.rs.getSurface(MAIN_SURFACE_ID)),
      })
      return true
    } catch (err) {
      // 已落盘消息被本地 RendererState 拒绝：原子回滚后重拉快照并显示非阻塞提示，绝不清空布局。
      this.emit({ error: `工作区增量更新未通过校验：${errorSummary(err)}` })
      this.eventBuffer.push(ev)
      this.requestReload()
      return false
    }
  }

  /** 全量快照重放：在全新 mp/rs 上重放，成功后才替换引用，失败保留旧树。 */
  private applyFullSnapshot(snap: UiWorkspaceSnapshot, style: A2uiStyle): { mp: MessageProcessor; rs: RendererState } {
    const next = this.createEngine(style)
    try {
      const messages = Array.isArray(snap.messages) ? snap.messages : []
      if (messages.length > 0) {
        next.rs.apply(messages)
      }
      if (!next.rs.getSurface(MAIN_SURFACE_ID)) {
        next.rs.apply(buildDefaultWorkspaceSnapshot())
      }
    } catch (err) {
      next.mp.dispose()
      throw err
    }
    return next
  }

  private requestReload() {
    if (this.refCount === 0) return
    if (this.reloadInFlight) {
      this.reloadAgain = true
      return
    }
    void this.refreshSnapshot(this.generation)
  }

  /** 对外手动重新加载 / 对齐快照。 */
  reloadSnapshot(): Promise<void> {
    this.reloadAgain = true
    if (this.reloadInFlight) return this.reloadInFlight
    return this.refreshSnapshot(this.generation)
  }

  private refreshSnapshot(gen: number): Promise<void> {
    if (this.reloadInFlight) return this.reloadInFlight
    this.emit({ loading: true })

    const run = (async () => {
      let passes = 0
      try {
        do {
          this.reloadAgain = false
          passes += 1
          const snap = await getUiWorkspace()
          if (gen !== this.generation) return

          const style = this.currentStyle
          const next = this.applyFullSnapshot(snap, style)
          const oldMp = this.mp
          this.mp = next.mp
          this.rs = next.rs
          this.revision = snap.revision
          this.persistedMessages = [...(snap.messages ?? [])]
          this.initialLoadDone = true
          if (oldMp && oldMp !== next.mp) oldMp.dispose()

          const buffered = this.eventBuffer
          this.eventBuffer = []
          const plan = drainBufferedWorkspaceEvents(this.revision, buffered)

          let applyFailed = false
          for (const batch of plan.batches) {
            const messages = Array.isArray(batch.messages) ? batch.messages : []
            try {
              this.rs.apply(messages)
              this.persistedMessages = [...this.persistedMessages, ...messages]
              this.revision = batch.revision ?? this.revision
            } catch (err) {
              applyFailed = true
              this.emit({ error: `工作区增量更新未通过校验：${errorSummary(err)}` })
              break
            }
          }
          if (applyFailed || plan.needReload) {
            this.reloadAgain = true
          }

          this.emit({
            revision: this.revision,
            surface: this.rs.getSurface(MAIN_SURFACE_ID),
            hasBrowserView: hasReachableBrowser(this.rs.getSurface(MAIN_SURFACE_ID)),
            hasSidebarView: hasReachableSidebarSurface(this.rs.getSurface(MAIN_SURFACE_ID)),
          })
          if (!applyFailed && !this.reloadAgain) {
            this.emit({ error: null })
          }
        } while (this.reloadAgain && passes < 4 && gen === this.generation)
      } catch (err) {
        if (gen === this.generation) {
          this.emit({ error: `拉取主工作区快照失败：${errorSummary(err)}` })
        }
      } finally {
        if (gen === this.generation) {
          this.emit({ loading: false })
        }
      }
    })().finally(() => {
      if (this.reloadInFlight === run) {
        this.reloadInFlight = null
      }
      // 达到单轮 4 次上限后若队列里还有新批次，交给后续实时事件/下一次重试继续对齐。
      if (gen === this.generation && this.eventBuffer.length > 0 && this.initialLoadDone) {
        const rest = this.eventBuffer.splice(0)
        for (const ev of rest) this.handleSseEvent(ev)
      }
    })

    this.reloadInFlight = run
    return run
  }

  /**
   * 二级风格切换：读取当前 main dataModel 快照，用目标风格目录新建 mp/rs，
   * 重放持久化消息 + 追加根路径 dataModel 覆盖消息；不改 revision、不发 HTTP 写请求、不调模型。
   */
  setStyle(nextStyle: A2uiStyle): void {
    if (nextStyle === this.currentStyle && this.mp && this.rs) {
      return
    }
    this.ensureEngine()
    const currentSurface = this.rs?.getSurface(MAIN_SURFACE_ID)
    const dataModelSnapshot = readSurfaceDataModelSnapshot(currentSurface)
    const replay = buildSkinSwitchReplayMessages(this.persistedMessages, dataModelSnapshot)

    const next = this.createEngine(nextStyle)
    try {
      next.rs.apply(replay)
      if (!next.rs.getSurface(MAIN_SURFACE_ID)) {
        next.rs.apply(buildDefaultWorkspaceSnapshot())
      }
    } catch (err) {
      next.mp.dispose()
      this.emit({ error: `切换 A2UI 风格失败：${errorSummary(err)}` })
      return
    }

    const oldMp = this.mp
    this.currentStyle = nextStyle
    this.mp = next.mp
    this.rs = next.rs
    if (oldMp && oldMp !== next.mp) oldMp.dispose()
    this.emit({
      style: nextStyle,
      surface: next.rs.getSurface(MAIN_SURFACE_ID),
      hasBrowserView: hasReachableBrowser(next.rs.getSurface(MAIN_SURFACE_ID)),
      hasSidebarView: hasReachableSidebarSurface(next.rs.getSurface(MAIN_SURFACE_ID)),
      epoch: this.snapshot.epoch + 1,
    })
  }

  /** 当前 main 树中是否存在可达 BrowserView。 */
  hasBrowserView(): boolean {
    return hasReachableBrowser(this.rs?.getSurface(MAIN_SURFACE_ID))
  }

  /**
   * 用户操作通道提交 BrowserView 插入/隐藏到 main 树：expected_revision 取最新已知 revision，
   * 409 revision_conflict 自动重拉快照后基于新树重建组件补丁重试一次。
   */
  async setBrowserViewVisible(visible: boolean, instanceId?: string): Promise<boolean> {
    if (this.revision === null) {
      await this.refreshSnapshot(this.generation)
    }
    for (let attempt = 0; attempt < 2; attempt += 1) {
      const surface = this.rs?.getSurface(MAIN_SURFACE_ID)
      if (!surface || this.revision === null) {
        this.emit({ error: "主工作区尚未就绪，暂时无法调整浏览器视图" })
        return false
      }
      const upserts = buildBrowserComponentsUpdate(readPlainComponents(surface), {
        present: visible,
        instanceId,
      })
      if (!upserts) return true
      this.emit({ updating: true })

      const messages = [{
        version: "1.0",
        updateComponents: {
          surfaceId: MAIN_SURFACE_ID,
          components: upserts,
        },
      }] as unknown as AgentToRendererMessage[]

      try {
        const res = await commitUiWorkspaceMessages({
          expected_revision: this.revision,
          messages,
          reason: visible ? "显示浏览器视图" : "隐藏浏览器视图",
        })
        const nextRevision = typeof res?.revision === "number" ? res.revision : this.revision + 1
        if (this.rs && nextRevision > this.revision) {
          try {
            this.rs.apply(messages)
            this.persistedMessages = [...this.persistedMessages, ...messages]
            this.revision = nextRevision
            this.emit({
              revision: nextRevision,
              surface: this.rs.getSurface(MAIN_SURFACE_ID),
              hasBrowserView: hasReachableBrowser(this.rs.getSurface(MAIN_SURFACE_ID)),
              error: null,
            })
          } catch {
            this.requestReload()
          }
        } else if (this.rs) {
          this.emit({ hasBrowserView: hasReachableBrowser(this.rs.getSurface(MAIN_SURFACE_ID)) })
        }
        this.emit({ updating: false })
        return true
      } catch (err) {
        if (isRevisionConflictError(err) && attempt === 0) {
          await this.refreshSnapshot(this.generation)
          continue
        }
        this.emit({ error: `调整浏览器视图失败：${errorSummary(err)}`, updating: false })
        return false
      }
    }
    this.emit({ updating: false })
    return false
  }

  /** 当前 main 树中是否存在可达 SidebarView。 */
  hasSidebarView(): boolean {
    return hasReachableSidebarSurface(this.rs?.getSurface(MAIN_SURFACE_ID))
  }

  /**
   * 用户操作通道提交 SidebarView 插入/隐藏到 main 树：与 setBrowserViewVisible 一样
   * 乐观并发（expected_revision + 409 后重拉快照重试一次），并维护 updating 标记。
   */
  async setSidebarViewVisible(visible: boolean, width?: number): Promise<boolean> {
    if (this.revision === null) {
      await this.refreshSnapshot(this.generation)
    }
    for (let attempt = 0; attempt < 2; attempt += 1) {
      const surface = this.rs?.getSurface(MAIN_SURFACE_ID)
      if (!surface || this.revision === null) {
        this.emit({ error: "主工作区尚未就绪，暂时无法调整侧栏" })
        return false
      }
      const upserts = buildSidebarComponentsUpdate(readPlainComponents(surface), {
        present: visible,
        ...(width !== undefined ? { width } : {}),
      })
      if (!upserts) return true
      this.emit({ updating: true })

      const messages = [{
        version: "1.0",
        updateComponents: {
          surfaceId: MAIN_SURFACE_ID,
          components: upserts,
        },
      }] as unknown as AgentToRendererMessage[]

      try {
        const res = await commitUiWorkspaceMessages({
          expected_revision: this.revision,
          messages,
          reason: visible ? "显示会话侧栏" : "隐藏会话侧栏",
        })
        const nextRevision = typeof res?.revision === "number" ? res.revision : this.revision + 1
        if (this.rs && nextRevision > this.revision) {
          try {
            this.rs.apply(messages)
            this.persistedMessages = [...this.persistedMessages, ...messages]
            this.revision = nextRevision
            this.emit({
              revision: nextRevision,
              surface: this.rs.getSurface(MAIN_SURFACE_ID),
              hasBrowserView: hasReachableBrowser(this.rs.getSurface(MAIN_SURFACE_ID)),
              hasSidebarView: hasReachableSidebarSurface(this.rs.getSurface(MAIN_SURFACE_ID)),
              updating: false,
              error: null,
            })
          } catch {
            this.requestReload()
            this.emit({ updating: false })
          }
        } else if (this.rs) {
          this.emit({
            hasSidebarView: hasReachableSidebarSurface(this.rs.getSurface(MAIN_SURFACE_ID)),
            updating: false,
          })
        } else {
          this.emit({ updating: false })
        }
        return true
      } catch (err) {
        if (isRevisionConflictError(err) && attempt === 0) {
          await this.refreshSnapshot(this.generation)
          continue
        }
        this.emit({ error: `调整会话侧栏失败：${errorSummary(err)}`, updating: false })
        return false
      }
    }
    this.emit({ updating: false })
    return false
  }

  /**
   * 手动触发「装修」：通过当前窗口上下文发送一条用户可见的装修请求消息给模型，
   * 由模型随后用 ui_get / ui_update 在默认骨架上做风格统一装修。绝不在后台静默调模型。
   */
  async requestDecorations(): Promise<boolean> {
    const ctx = this.windowContext
    if (!ctx) {
      this.emit({ error: "当前窗口会话尚未就绪，无法发起装修" })
      return false
    }
    await ctx.sendVisibleMessage(DECORATE_UI_PROMPT)
    return true
  }
}

let mainWorkspaceController: WorkspaceController | null = null

/** 主窗口共享的单一控制器单例（配 acquire/release 引用计数，保证全窗口只有一条工作区 SSE）。 */
export function getMainWorkspaceController(): WorkspaceController {
  if (!mainWorkspaceController) {
    mainWorkspaceController = new WorkspaceController()
  }
  return mainWorkspaceController
}
