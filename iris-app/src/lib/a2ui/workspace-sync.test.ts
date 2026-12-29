import assert from "node:assert/strict";
import test from "node:test";
import path from "node:path";
import { registerHooks } from "node:module";
import { fileURLToPath } from "node:url";
import { createJiti } from "jiti";
import { RendererState } from "@a2ui/agent";
import type { AgentToRendererMessage } from "@a2ui/web_core/v1_0";

import type { UiWorkspaceSseEvent } from "./api.ts";
import type { A2uiStyle } from "./types.ts";
import { buildDefaultWorkspaceSnapshot } from "./catalog.ts";
import type {
  PlainComponent,
  WorkspaceBatchDecision,
  WorkspaceDrainPlan,
} from "./workspace-controller.ts";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const SRC_DIR = path.resolve(HERE, "../..");

// workspace-controller.ts 依赖 catalog-react.ts（含 CSS 与 .tsx），沿用 a2ui.test.ts 的钩子加载方式。
registerHooks({
  load(url: string, context: unknown, nextLoad: (u: string, c: unknown) => unknown) {
    if (url.endsWith(".css")) {
      return { format: "module", shortCircuit: true, source: "export default {};" };
    }
    return nextLoad(url, context);
  },
} as never);

const jiti = createJiti(import.meta.url, {
  jsx: true,
  alias: { "@": SRC_DIR },
});

type Mod = typeof import("./workspace-controller.ts");
let mod: Mod;

async function getMod(): Promise<Mod> {
  if (!mod) mod = (await jiti.import("./workspace-controller.ts")) as Mod;
  return mod;
}

function wsEvent(baseRevision: number, revision: number, tag = "t"): UiWorkspaceSseEvent {
  return {
    type: "workspace",
    base_revision: baseRevision,
    revision,
    messages: [
      {
        version: "1.0",
        updateDataModel: { surfaceId: "main", path: `/last`, value: `${tag}-${revision}` },
      } as unknown as AgentToRendererMessage,
    ],
  };
}

test("decideWorkspaceBatch：连续增量 apply、旧重复 ignore、跳号与乱序重叠 reload", async () => {
  const m = await getMod();
  assert.equal(m.decideWorkspaceBatch(3, { base_revision: 3, revision: 4 }), "apply");
  assert.equal(m.decideWorkspaceBatch(0, { base_revision: 0, revision: 1 }), "apply");

  // 旧重复或已被包含的批次忽略
  assert.equal(m.decideWorkspaceBatch(4, { base_revision: 3, revision: 4 }), "ignore");
  assert.equal(m.decideWorkspaceBatch(5, { base_revision: 3, revision: 4 }), "ignore");

  // 跳号（缺中间批次）与部分重叠/乱序不连续：重新拉快照
  assert.equal(m.decideWorkspaceBatch(3, { base_revision: 5, revision: 6 }), "reload");
  assert.equal(m.decideWorkspaceBatch(4, { base_revision: 3, revision: 5 }), "reload");
  assert.equal(m.decideWorkspaceBatch(3, { base_revision: 3, revision: 3 }), "ignore");
  assert.equal(m.decideWorkspaceBatch(null, { base_revision: 0, revision: 1 }), "reload");
  assert.equal(m.decideWorkspaceBatch(3, {}), "reload");
  assert.equal(m.decideWorkspaceBatch(3, { base_revision: Number.NaN, revision: 4 }), "reload");

  const decisions: WorkspaceBatchDecision[] = [
    m.decideWorkspaceBatch(1, { base_revision: 1, revision: 2 }),
    m.decideWorkspaceBatch(2, { base_revision: 3, revision: 4 }),
  ];
  assert.deepEqual(decisions, ["apply", "reload"]);
});

test("drainBufferedWorkspaceEvents：缓存批次排序去重、连续前缀应用与跳号标记重拉", async () => {
  const m = await getMod();

  // 乱序缓存 + 重复批次：排序后从 base 2 连续应用 3、4；revision <= 2 的旧批次直接丢弃
  const drain: WorkspaceDrainPlan = m.drainBufferedWorkspaceEvents(2, [
    wsEvent(3, 4),
    wsEvent(2, 3),
    wsEvent(2, 3),
    wsEvent(1, 2),
  ]);
  assert.equal(drain.needReload, false);
  assert.equal(drain.nextRevision, 4);
  assert.deepEqual(drain.batches.map((b) => b.revision), [3, 4]);

  // 有连续前缀 + 后续跳号：返回可应用前缀并标记 needReload
  const gapPlan = m.drainBufferedWorkspaceEvents(5, [
    wsEvent(7, 8),
    wsEvent(5, 6),
  ]);
  assert.equal(gapPlan.needReload, true);
  assert.equal(gapPlan.nextRevision, 6);
  assert.deepEqual(gapPlan.batches.map((b) => b.revision), [6]);

  // 第一条就跳号：无增量批次、直接重拉
  const coldGap = m.drainBufferedWorkspaceEvents(0, [wsEvent(4, 5)]);
  assert.equal(coldGap.needReload, true);
  assert.equal(coldGap.nextRevision, 0);
  assert.deepEqual(coldGap.batches, []);
});

test("SSE payload 规范化：hello 的 a2ui_style 优先于 style、mode/ui_style/workspace 分支正确", async () => {
  const m = await getMod();
  assert.deepEqual(
    m.uiStateSyncFromSseEvent({ type: "hello", mode: "a2ui_responsive", a2ui_style: "m3e", style: "basic" }),
    { mode: "a2ui_responsive", style: "m3e" }
  );
  assert.deepEqual(
    m.uiStateSyncFromSseEvent({ type: "hello", mode: "preset_compact", style: "shadcn" }),
    { mode: "preset_compact", style: "shadcn" }
  );
  assert.deepEqual(
    m.uiStateSyncFromSseEvent({ type: "mode", mode: "a2ui_responsive" }),
    { mode: "a2ui_responsive" }
  );
  assert.deepEqual(
    m.uiStateSyncFromSseEvent({ type: "ui_style", style: "void_console" }),
    { style: "void_console" }
  );
  assert.deepEqual(m.uiStateSyncFromSseEvent({ type: "workspace" }), {});

  assert.equal(m.helloNeedsSnapshotReload({ type: "hello", revision: 7 }, 5), true);
  assert.equal(m.helloNeedsSnapshotReload({ type: "hello", revision: 5 }, 5), false);
  assert.equal(m.helloNeedsSnapshotReload({ type: "hello", revision: 7 }, null), false);
  assert.equal(m.helloNeedsSnapshotReload({ type: "hello" }, 5), false);
  assert.equal(m.helloNeedsSnapshotReload({ type: "mode", revision: 7 }, 5), false);
});

test("buildSkinSwitchReplayMessages：重放持久化消息 + dataModel 快照覆盖，空序列补默认 main", async () => {
  const m = await getMod();
  const persisted = buildDefaultWorkspaceSnapshot();
  const formSnapshot = { form: { name: "未落库草稿", auto: true }, _host: { splits: { root: [60, 40] } } };

  const replay = m.buildSkinSwitchReplayMessages(persisted, formSnapshot);
  assert.equal(replay.length, persisted.length + 1);
  assert.equal(replay[0], persisted[0]);
  const last = replay[replay.length - 1] as unknown as {
    version: string;
    updateDataModel: { surfaceId: string; path: string; value: unknown };
  };
  assert.equal(last.version, "1.0");
  assert.deepEqual(last.updateDataModel, {
    surfaceId: "main",
    path: "/",
    value: formSnapshot,
  });
  assert.equal(persisted.length, 1, "不得修改调用方传入的持久化数组");

  // 无 dataModel 快照（undefined / 非对象）时不追加覆盖消息
  assert.equal(m.buildSkinSwitchReplayMessages(persisted, undefined).length, 1);
  assert.equal(m.buildSkinSwitchReplayMessages(persisted, null).length, 1);
  assert.equal(m.buildSkinSwitchReplayMessages(persisted, 42).length, 1);

  // 空持久化序列或缺少 main 的 createSurface 时用默认快照兜底
  const emptyReplay = m.buildSkinSwitchReplayMessages([], { form: { v: 1 } });
  assert.equal(emptyReplay.length, 2);
  assert.equal((emptyReplay[0] as { createSurface?: { surfaceId: string } }).createSurface?.surfaceId, "main");

  // 用真实 MessageProcessor + RendererState 验证换肤重放后组件与本地表单值同时恢复
  const reactMod = (await jiti.import("./catalog-react.ts")) as {
    createA2uiMessageProcessor: (catalog: unknown, handlers?: unknown) => never;
    irisReactCatalog: (style: A2uiStyle) => unknown;
  };
  const persistedWithForm = [
    ...persisted,
    {
      version: "1.0",
      updateDataModel: { surfaceId: "main", path: "/form/name", value: "已落库初值" },
    } as unknown as AgentToRendererMessage,
  ];
  for (const style of ["iris", "m3e", "void_console"] as A2uiStyle[]) {
    const mp = reactMod.createA2uiMessageProcessor(reactMod.irisReactCatalog(style), undefined);
    const rs = RendererState.of(mp);
    const msgs = m.buildSkinSwitchReplayMessages(persistedWithForm, { ...formSnapshot, extra: style });
    rs.apply(msgs);
    const surface = rs.getSurface("main")!;
    assert.deepEqual(surface.dataModel.get("/form/name"), "未落库草稿");
    assert.deepEqual(surface.dataModel.get("/extra"), style);
    assert.deepEqual(surface.dataModel.get("/form/auto"), true);
    mp.dispose();
  }
});

test("错误识别：409 revision_conflict 与 nothing_to_undo 精确区分", async () => {
  const m = await getMod();
  const { UiApiError } = (await jiti.import("./api.ts")) as typeof import("./api.ts");
  assert.equal(
    m.isRevisionConflictError(new UiApiError("界面已被更新，请基于最新版本重试", 409, "revision_conflict", 8)),
    true
  );
  assert.equal(m.isRevisionConflictError(new UiApiError("栈空", 409, "nothing_to_undo")), false);
  assert.equal(m.isRevisionConflictError({ error: "revision_conflict", revision: 9 }), true);
  assert.equal(m.isRevisionConflictError({ code: "revision_conflict" }), true);
  assert.equal(m.isRevisionConflictError(new Error("network failed")), false);
  assert.equal(m.isRevisionConflictError(null), false);

  assert.equal(m.isNothingToUndoError(new UiApiError("nothing_to_undo", 409, "nothing_to_undo")), true);
  assert.equal(m.isNothingToUndoError({ error: "nothing_to_undo" }), true);
  assert.equal(m.isNothingToUndoError(new UiApiError("conflict", 409, "revision_conflict")), false);
});

test("buildBrowserComponentsUpdate：BrowserView 插入/实例切换/隐藏与幂等性", async () => {
  const m = await getMod();
  const base: PlainComponent[] = [
    { id: "root", component: "Column", children: ["conversation"] },
    { id: "conversation", component: "ConversationView" },
  ];

  const insert = m.buildBrowserComponentsUpdate(base, { present: true, instanceId: "inst-1" });
  assert.ok(insert, "默认 Column 布局可插入 BrowserView");
  const rootUpdate = insert!.find((c) => c.id === "root")!;
  assert.deepEqual(rootUpdate.children, ["conversation", "iris_browser"]);
  const browserComp = insert!.find((c) => c.component === "BrowserView")!;
  assert.equal(browserComp.instanceId, "inst-1");

  // 已存在可达 BrowserView 时不重复插入；切换实例时只更新 instanceId
  const withBrowser = [...base.slice(0, 1), { ...base[1] }, browserComp];
  const withRootRef = [
    rootUpdate,
    { id: "conversation", component: "ConversationView" },
    browserComp,
  ];
  assert.equal(m.buildBrowserComponentsUpdate(withRootRef, { present: true }), null);
  assert.equal(m.buildBrowserComponentsUpdate(withRootRef, { present: true, instanceId: "inst-1" }), null);
  const switchInst = m.buildBrowserComponentsUpdate(withRootRef, { present: true, instanceId: "inst-2" });
  assert.equal(switchInst?.length, 1);
  assert.equal(switchInst?.[0].instanceId, "inst-2");
  assert.ok(withBrowser.length > 0);

  // 隐藏只改父容器 children，不把 BrowserView 组件放进更新批（避免孤儿组件拓扑报错）
  const removed = m.buildBrowserComponentsUpdate(withRootRef, { present: false });
  assert.equal(removed?.length, 1);
  assert.equal(removed?.[0].id, "root");
  assert.deepEqual(removed?.[0].children, ["conversation"]);
  assert.equal(m.buildBrowserComponentsUpdate(base, { present: false }), null);

  // 非数组 children 的 Card 根：回退用 Column 包装原 child 与 BrowserView
  const cardRoot: PlainComponent[] = [
    { id: "root", component: "Card", child: "conversation" },
    { id: "conversation", component: "ConversationView" },
  ];
  const cardInsert = m.buildBrowserComponentsUpdate(cardRoot, { present: true });
  assert.equal(cardInsert?.length, 3);
  const cardRootAfter = cardInsert!.find((c) => c.id === "root")!;
  assert.equal(cardRootAfter.child, "iris_browser_col");
});

test("WorkspaceController 状态机：SSE 先订阅缓存补批、跳号重拉、换肤零写请求保留草稿、409 重试", async () => {
  const m = await getMod();
  const { buildDefaultWorkspaceSnapshot: buildDefault } = await jiti.import("./catalog.ts") as typeof import("./catalog.ts");

  // Node 测试环境补齐 subscribeUiWorkspaceEvents 用到的 window 定时器。
  const prevWindow = (globalThis as { window?: unknown }).window;
  (globalThis as { window?: unknown }).window = {
    setTimeout: globalThis.setTimeout.bind(globalThis),
    clearTimeout: globalThis.clearTimeout.bind(globalThis),
  };

  let ssePush: ((chunk: string) => void) | null = null;
  const sseEncoder = new TextEncoder();
  const sseStream = new ReadableStream<Uint8Array>({
    start(controller) {
      ssePush = (chunk: string) => controller.enqueue(sseEncoder.encode(chunk));
    },
  });

  let serverRevision = 2;
  let serverDataValue = "snap";
  let getCount = 0;
  const postBodies: Array<{ expected_revision: number; messages: unknown[] }> = [];
  let failNextPostConflict = false;

  const snapshotBody = () => ({
    schema_version: 1,
    surface_id: "main",
    revision: serverRevision,
    messages: [
      ...buildDefault(),
      {
        version: "1.0",
        updateDataModel: { surfaceId: "main", path: "/k", value: serverDataValue },
      },
    ],
  });

  const prevFetch = globalThis.fetch;
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const method = (init?.method ?? "GET").toUpperCase();
    if (url.endsWith("/api/ui/workspace/events")) {
      return new Response(sseStream, { status: 200, headers: { "Content-Type": "text/event-stream" } });
    }
    if (url.endsWith("/api/ui/workspace") && method === "GET") {
      getCount += 1;
      await new Promise((r) => setTimeout(r, 25));
      return new Response(JSON.stringify(snapshotBody()), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    }
    if (url.endsWith("/api/ui/workspace/messages") && method === "POST") {
      const body = JSON.parse(String(init?.body ?? "{}")) as { expected_revision: number; messages: unknown[] };
      postBodies.push(body);
      if (failNextPostConflict) {
        failNextPostConflict = false;
        return new Response(JSON.stringify({ error: "revision_conflict", revision: serverRevision }), { status: 409 });
      }
      if (body.expected_revision !== serverRevision) {
        return new Response(JSON.stringify({ error: "revision_conflict", revision: serverRevision }), { status: 409 });
      }
      serverRevision += 1;
      return new Response(JSON.stringify({ ok: true, revision: serverRevision }), { status: 200 });
    }
    return new Response("not found", { status: 404 });
  }) as typeof fetch;

  const sendSse = (ev: UiWorkspaceSseEvent) => {
    ssePush?.(`event: workspace\ndata: ${JSON.stringify(ev)}\n\n`);
  };
  const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

  const controller = new m.WorkspaceController("iris");
  try {
    const release = controller.acquire();
    await sleep(10);
    // 首拉尚未返回时推送缓存批次：rev3、重复 rev3、rev4
    sendSse({
      type: "workspace", base_revision: 2, revision: 3,
      messages: [{ version: "1.0", updateDataModel: { surfaceId: "main", path: "/k", value: "inc3" } } as unknown as AgentToRendererMessage],
    });
    sendSse({
      type: "workspace", base_revision: 2, revision: 3,
      messages: [{ version: "1.0", updateDataModel: { surfaceId: "main", path: "/k", value: "dup3" } } as unknown as AgentToRendererMessage],
    });
    sendSse({
      type: "workspace", base_revision: 3, revision: 4,
      messages: [{ version: "1.0", updateDataModel: { surfaceId: "main", path: "/k", value: "inc4" } } as unknown as AgentToRendererMessage],
    });
    await sleep(80);

    assert.equal(controller.getSnapshot().revision, 4, "缓存批次连续补应用后 revision 对齐到 4");
    assert.equal(controller.getSnapshot().surface?.dataModel.get("/k"), "inc4", "重复事件被忽略，最终为 rev4 值");

    // 推送跳号批次 base 6 -> 7（当前为 4，缺 rev5/6）：触发单飞重拉快照
    serverRevision = 7;
    serverDataValue = "snap7";
    const getBeforeGap = getCount;
    sendSse({
      type: "workspace", base_revision: 6, revision: 7,
      messages: [{ version: "1.0", updateDataModel: { surfaceId: "main", path: "/k", value: "inc7" } } as unknown as AgentToRendererMessage],
    });
    await sleep(120);
    assert.ok(getCount > getBeforeGap, "跳号触发重新拉取快照");
    assert.equal(controller.getSnapshot().revision, 7);
    assert.equal(controller.getSnapshot().surface?.dataModel.get("/k"), "snap7");

    // 换肤：本地未落库草稿保留、revision 不变、不发 HTTP 写请求
    const beforeSkinSurface = controller.getSnapshot().surface;
    beforeSkinSurface?.dataModel.set("/form/draft", "本地未落库草稿");
    const postsBeforeSkin = postBodies.length;
    controller.setStyle("m3e");
    const afterSkin = controller.getSnapshot();
    assert.equal(afterSkin.style, "m3e");
    assert.equal(afterSkin.revision, 7);
    assert.notEqual(afterSkin.surface, beforeSkinSurface, "换肤替换了新的 surface 实例");
    assert.equal(afterSkin.surface?.dataModel.get("/form/draft"), "本地未落库草稿");
    assert.equal(postBodies.length, postsBeforeSkin, "换肤过程零 HTTP 写请求");

    // setBrowserViewVisible：首次 409 revision_conflict 后自动重拉快照并重试成功
    serverRevision = 8;
    serverDataValue = "snap8";
    failNextPostConflict = true;
    const ok = await controller.setBrowserViewVisible(true, "inst-9");
    assert.equal(ok, true);
    assert.equal(postBodies.length, postsBeforeSkin + 2, "首次失败后共发起 2 次提交");
    assert.equal(postBodies[0].expected_revision, 7);
    assert.equal(postBodies[1].expected_revision, 8, "重拉快照后 expected_revision 更新为最新 8");
    assert.equal(controller.getSnapshot().revision, 9);
    assert.equal(controller.hasBrowserView(), true);

    // 幂等：已显示同一实例时再次开启不发起提交
    const postsAfterOpen = postBodies.length;
    assert.equal(await controller.setBrowserViewVisible(true, "inst-9"), true);
    assert.equal(postBodies.length, postsAfterOpen);

    release();
    assert.equal(controller.getSnapshot().surface, undefined, "release 到 0 后清理 mp/rs");
  } finally {
    globalThis.fetch = prevFetch;
    if (prevWindow === undefined) delete (globalThis as { window?: unknown }).window;
    else (globalThis as { window?: unknown }).window = prevWindow;
  }
});

test("buildSidebarComponentsUpdate：默认树可达、隐藏移除引用、再插入到 Row 根首位且幂等", async () => {
  const { buildSidebarComponentsUpdate } = await getMod();
  const initial = [
    { id: "root", component: "Row", children: ["sidebar", "conversation"] },
    { id: "sidebar", component: "SidebarView" },
    { id: "conversation", component: "Column", children: ["stream", "composer"] },
    { id: "stream", component: "MessageStreamView" },
    { id: "composer", component: "ComposerView" },
  ];

  // 已显示：重复显示返回 null（幂等）
  assert.equal(buildSidebarComponentsUpdate(initial, { present: true }), null);
  // 改宽度：只更新 sidebar 节点
  const resized = buildSidebarComponentsUpdate(initial, { present: true, width: 320 });
  assert.ok(resized && resized.length === 1 && resized[0].width === 320);

  // 隐藏：移除父 children 中的 sidebar 引用（孤儿节点保留不影响 rs.apply）
  const hidden = buildSidebarComponentsUpdate(initial, { present: false });
  assert.ok(hidden && hidden.length === 1);
  assert.deepEqual(hidden![0].children, ["conversation"]);

  // 基于隐藏后的树再插入：sidebar 放回 Row 根首位
  const hiddenTree = [
    { id: "root", component: "Row", children: ["conversation"] },
    { id: "sidebar", component: "SidebarView" },
    { id: "conversation", component: "Column", children: ["stream", "composer"] },
  ];
  const shown = buildSidebarComponentsUpdate(hiddenTree, { present: true, width: 300 });
  assert.ok(shown);
  assert.deepEqual(shown!.find((c) => c.id === "root")!.children, ["sidebar", "conversation"]);
  assert.equal(shown!.find((c) => c.id === "sidebar")!.width, 300);

  // 非 Row/Column 根不强行改写 root
  assert.equal(
    buildSidebarComponentsUpdate(
      [
        { id: "root", component: "Card", child: "body" },
        { id: "body", component: "Text", text: "x" },
      ],
      { present: true }
    ),
    null
  );
});

test("requestDecorations：通过 windowContext 发送用户可见装修请求，未挂载上下文时返回 false", async () => {
  const { WorkspaceController, DECORATE_UI_PROMPT } = await getMod();
  const c = new WorkspaceController();
  assert.equal(await c.requestDecorations(), false);

  const sent: string[] = [];
  c.setWindowContext({
    agentRef: "local",
    contextId: "ctx_1",
    renderConversation: () => null,
    renderBrowser: () => null,
    sendVisibleMessage: (text: string) => {
      sent.push(text);
    },
    switchConversation: () => {},
    openBrowserInstance: () => {},
    openSettings: () => {},
    openTools: () => {},
  });
  assert.equal(await c.requestDecorations(), true);
  assert.deepEqual(sent, [DECORATE_UI_PROMPT]);
  assert.ok(DECORATE_UI_PROMPT.includes("【界面装修请求】"));
});

