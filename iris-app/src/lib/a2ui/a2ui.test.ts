import assert from "node:assert/strict";
import test from "node:test";
import path from "node:path";
import { registerHooks } from "node:module";
import { fileURLToPath } from "node:url";
import { createJiti } from "jiti";
import { RendererState, A2uiRequestProcessor, ExpressCompiler, ExpressFormatFactory } from "@a2ui/agent";
import { STRICT_VALIDATION } from "@a2ui/web_core";

import {
  A2UI_STYLES,
  type A2uiStyle,
} from "./types.ts";
import {
  A2UI_CATALOG_ID,
  A2UI_LAYOUT_EXAMPLES,
  ALLOWED_UI_ACTIONS,
  buildDefaultWorkspaceSnapshot,
  irisPromptCatalog,
} from "./catalog.ts";
import {
  checkRawActionAllowed,
  classifyOutboundMessage,
  executeWorkspaceAction,
} from "./actions.ts";
import {
  computeTrendGeometry,
  normalizeSplitSizes,
  splitDataPath,
} from "./trend.ts";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const SRC_DIR = path.resolve(HERE, "../..");

// catalog-react.ts 顶部带 CSS import、底层 ui/* 为 .tsx JSX；测试环境用 Node 钩子忽略 CSS 并用仓库已有 jiti 转译 JSX。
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

const EXPECTED_COMPONENTS = [
  "Row", "Column", "List", "Card", "Text", "Button", "TextField", "CheckBox", "Switch",
  "ChoicePicker", "Divider", "Tabs", "Split", "ConversationView", "BrowserView",
  "MessageStreamView", "SidebarView", "ComposerView",
  "StatGroup", "Stat", "Trend", "StepList", "DataTable", "Badge",
].sort();

const EXPECTED_STYLES: A2uiStyle[] = [
  "iris", "basic", "shadcn", "lobehub", "m3e", "copilotkit",
  "void_default", "void_aurora", "void_capsule", "void_console",
  "void_dune", "void_iris", "void_orbit", "void_paper",
];

test("A2UI_STYLES 14 项枚举、顺序、分组与标签色齐全", () => {
  assert.equal(A2UI_STYLES.length, 14);
  assert.deepEqual(A2UI_STYLES.map((s) => s.id), EXPECTED_STYLES);
  A2UI_STYLES.forEach((item, index) => {
    assert.equal(item.group, index < 6 ? "kit" : "voidable", `${item.id} 分组`);
    assert.ok(item.label.length >= 2, `${item.id} 中文标签非空`);
    assert.match(item.swatch, /^#[0-9a-fA-F]{6}$/, `${item.id} swatch 为 hex`);
  });
  assert.equal(A2UI_STYLES[0].label, "Iris 原生");
  assert.equal(A2UI_STYLES.find((s) => s.id === "void_console")?.label, "Voidable · 终端");
  assert.equal(A2UI_CATALOG_ID, "https://iris.local/catalogs/iris-main/v1/catalog.json");
});

test("目录白名单：无 MapView/Image/openUrl/functionCall 样式字段，函数仅纯计算白名单", () => {
  assert.deepEqual([...ALLOWED_UI_ACTIONS], ["send_message", "switch_conversation", "open_settings", "open_tools"]);
  const names = [...irisPromptCatalog.components.keys()].sort();
  assert.deepEqual(names, EXPECTED_COMPONENTS);
  for (const banned of ["Modal", "Image", "Video", "AudioPlayer", "Slider", "MapView"]) {
    assert.equal(irisPromptCatalog.components.has(banned), false, `禁止包含 ${banned}`);
  }
  assert.equal(irisPromptCatalog.functions.has("openUrl"), false);
  assert.deepEqual([...irisPromptCatalog.functions.keys()].sort(), [
    "@index", "and", "email", "formatNumber", "formatString", "length", "not", "numeric", "or", "regex", "required",
  ].sort());
  assert.equal(irisPromptCatalog.themeSchema?.safeParse({ accent: "#fff" }).success, false);

  const vs = irisPromptCatalog.validationSchema as { components: Record<string, { properties: Record<string, unknown> }> };
  for (const comp of Object.values(vs.components)) {
    for (const badProp of ["className", "style", "html", "color", "fontSize", "fontFamily", "borderRadius", "theme"]) {
      assert.ok(!(badProp in comp.properties), `组件属性不得包含 ${badProp}`);
    }
  }
});

test("14 个 irisReactCatalog(style) 组件名集合与 schema 完全一致", async () => {
  const reactMod = (await jiti.import("./catalog-react.ts")) as {
    irisReactCatalog: (style: A2uiStyle) => typeof irisPromptCatalog;
  };
  const baseValidation = JSON.stringify(irisPromptCatalog.validationSchema);
  for (const style of EXPECTED_STYLES) {
    const cat = reactMod.irisReactCatalog(style);
    assert.deepEqual([...cat.components.keys()].sort(), EXPECTED_COMPONENTS, style);
    assert.equal(cat.id, irisPromptCatalog.id);
    assert.equal(JSON.stringify(cat.validationSchema), baseValidation, `${style} 的 validationSchema 必须与纯 schema 目录一致`);
    // 抽组件 props 验证两目录 safeParse 结果一致
    const probe = { id: "c1", component: "Text", text: "你好", variant: "title", className: "x" };
    const propsOnly = (({ id: _id, component: _c, ...rest }) => rest)(probe);
    assert.equal(
      cat.components.get("Text")!.schema.safeParse(propsOnly).success,
      irisPromptCatalog.components.get("Text")!.schema.safeParse(propsOnly).success
    );
    assert.equal(cat.components.get("Text")!.schema.safeParse({ text: "t", variant: "title" }).success, true);
    assert.equal(cat.components.get("Text")!.schema.safeParse({ text: "t", variant: "hero" }).success, false);
  }
});

test("全部 A2UI_LAYOUT_EXAMPLES 经 A2uiRequestProcessor 编译并在 STRICT_VALIDATION 下应用零错误", () => {
  assert.ok(A2UI_LAYOUT_EXAMPLES.length >= 3);
  const compiler = new ExpressCompiler([irisPromptCatalog]);
  for (let i = 0; i < A2UI_LAYOUT_EXAMPLES.length; i += 1) {
    const compiled = compiler.compile(A2UI_LAYOUT_EXAMPLES[i], "main", true, "1.0");
    assert.ok(Array.isArray(compiled) && compiled.length > 0, `示例 ${i} 编译出消息`);
  }

  const reactModPromise = jiti.import("./catalog-react.ts") as Promise<{
    createA2uiMessageProcessor: (catalog: typeof irisPromptCatalog, handlers?: unknown) => never;
  }>;
  return reactModPromise.then(({ createA2uiMessageProcessor }) => {
    const rp = new A2uiRequestProcessor(
      [irisPromptCatalog],
      undefined,
      new ExpressFormatFactory()
    );
    const surfaceIdsSeen = new Set<string>();
    for (const dsl of A2UI_LAYOUT_EXAMPLES) {
      // 每个示例独立 rs（预置最小 main surface 供 update=true 增量更新），验证产物通过 STRICT_VALIDATION。
      const mp = createA2uiMessageProcessor(irisPromptCatalog, undefined);
      const rs = RendererState.of(mp);
      rs.apply({
        version: "1.0",
        createSurface: {
          surfaceId: "main",
          catalogId: A2UI_CATALOG_ID,
          components: [{ id: "root", component: "Column", children: [] }],
          dataModel: {},
        },
      });
      const parts = rp.parseResponse(`<a2ui>\n${dsl}\n</a2ui>`, { state: rs });
      assert.ok(parts.some((p) => p.type === "a2ui"));
      for (const id of rs.surfaceIds) surfaceIdsSeen.add(id);
      mp.dispose();
    }
    assert.ok(surfaceIdsSeen.has("main"));
    assert.ok(surfaceIdsSeen.has("card_metrics_1"));
    assert.equal(STRICT_VALIDATION.allowOrphanComponents, false);
  });
});

test("createA2uiMessageProcessor + RendererState 应用快照与增量消息，白名单动作放行、functionCall 拒绝", async () => {
  const { createA2uiMessageProcessor } = (await jiti.import("./catalog-react.ts")) as {
    createA2uiMessageProcessor: (
      catalog: unknown,
      handlers?: { onAction?: (e: { name: string }) => void; onError?: (m: string) => void }
    ) => {
      getSurface: (id: string) => { dispatchAction: (payload: unknown, sourceId: string) => Promise<void> } | undefined;
    };
  };

  const actions: Array<{ name: string; context?: Record<string, unknown> }> = [];
  const errors: string[] = [];
  const catalog = irisPromptCatalog;
  const mp = createA2uiMessageProcessor(catalog, {
    onAction: (event) => actions.push(event),
    onError: (msg) => errors.push(msg),
  });
  const rs = RendererState.of(mp);

  // 只通过 rs.apply 接收消息，不绕过 rs 调 mp.processMessages。
  rs.apply(buildDefaultWorkspaceSnapshot());
  rs.apply({
    version: "1.0",
    updateComponents: {
      surfaceId: "main",
      components: [
        { id: "root", component: "Column", children: ["conversation", "hello"] },
        { id: "conversation", component: "ConversationView" },
        { id: "hello", component: "Text", text: "初始" },
      ],
    },
  });
  rs.apply({
    version: "1.0",
    updateDataModel: { surfaceId: "main", path: "/form/text", value: "已更新文本" },
  });
  assert.ok(mp.getSurface("main"));

  // 非白名单动作：出站被拒并回调 onError，不进入 onAction。
  const main = mp.getSurface("main")!;
  await main.dispatchAction({ event: { name: "send_message", context: { text: "hi" }, userMessage: "hi" } }, "hello");
  await main.dispatchAction({ event: { name: "delete_all_data" } }, "hello");
  assert.equal(actions.length, 1);
  assert.equal(actions[0].name, "send_message");
  assert.equal(errors.length, 1);
  assert.match(errors[0], /非白名单/);

  // functionCall 前置拦截与出站分类。
  assert.ok(checkRawActionAllowed({ functionCall: { call: "openUrl", args: { url: "https://evil.test" } } }) !== null);
  assert.ok(checkRawActionAllowed({ event: { name: "send_message" } }) === null);
  const fcDisposition = classifyOutboundMessage({ functionCall: { call: "openUrl" } });
  assert.equal(fcDisposition.kind, "reject");

  // STRICT_VALIDATION 拒绝带 className 与未知组件。
  assert.throws(() => {
    rs.apply({
      version: "1.0",
      updateComponents: {
        surfaceId: "main",
        components: [{ id: "bad", component: "Text", text: "x", className: "text-red-500" }],
      },
    });
  });
  assert.throws(() => {
    rs.apply({
      version: "1.0",
      updateComponents: {
        surfaceId: "main",
        components: [{ id: "bad2", component: "MapView" }],
      },
    });
  });
});

test("executeWorkspaceAction 绑定窗口上下文而非全局会话", () => {
  const sent: string[] = [];
  const switched: string[] = [];
  let settings = 0;
  let tools = 0;
  const errs: string[] = [];
  const winCtx = {
    agentRef: "agent-a",
    contextId: "ctx-visible",
    renderConversation: () => null,
    renderBrowser: () => null,
    sendVisibleMessage: (text: string) => { sent.push(text); },
    switchConversation: (id: string) => { switched.push(id); },
    openBrowserInstance: () => {},
    openSettings: () => { settings += 1; },
    openTools: () => { tools += 1; },
  };
  const handlers = { onError: (m: string) => errs.push(m) };

  assert.equal(executeWorkspaceAction({ name: "send_message", context: { text: "来自上下文" } }, winCtx, handlers), true);
  assert.equal(executeWorkspaceAction({ name: "send_message", userMessage: "优先消息" }, winCtx, handlers), true);
  assert.equal(executeWorkspaceAction({ name: "send_message", context: { text: "x".repeat(4001) } }, winCtx, handlers), false);
  assert.deepEqual(sent, ["来自上下文", "优先消息"]);

  assert.equal(executeWorkspaceAction({ name: "switch_conversation", context: { conversation_id: "ctx-2" } }, winCtx, handlers), true);
  assert.deepEqual(switched, ["ctx-2"]);
  assert.equal(executeWorkspaceAction({ name: "open_settings" }, winCtx, handlers), true);
  assert.equal(executeWorkspaceAction({ name: "open_tools" }, winCtx, handlers), true);
  assert.equal(settings, 1);
  assert.equal(tools, 1);
  assert.equal(executeWorkspaceAction({ name: "not_allowed" }, winCtx, handlers), false);
  assert.ok(errs.length >= 2);
});

test("Trend SVG 坐标与 Split sizes 纯函数边界正确", () => {
  const line = computeTrendGeometry([10, 20, 15, 30], "line");
  assert.equal(line.points.length, 4);
  assert.equal(line.polyline.split(" ").length, 4);
  for (const p of line.points) {
    assert.ok(p.x >= 6 && p.x <= 234);
    assert.ok(p.y >= 6 && p.y <= 66);
    assert.ok(Number.isFinite(p.x) && Number.isFinite(p.y));
  }

  const bar = computeTrendGeometry([-5, 10, -2, 0, 8], "bar", 3);
  assert.equal(bar.bars.length, 3);
  for (const b of bar.bars) {
    assert.ok(b.height >= 1);
    assert.ok(Number.isFinite(b.y));
  }

  const single = computeTrendGeometry([42], "line");
  assert.equal(single.points.length, 1);
  assert.ok(single.points.every((p) => Number.isFinite(p.y)));

  const flat = computeTrendGeometry([5, 5, 5], "bar");
  assert.ok(flat.bars.every((b) => Number.isFinite(b.y) && Number.isFinite(b.height)));

  const empty = computeTrendGeometry([], "line");
  assert.equal(empty.points.length, 0);
  assert.equal(empty.polyline, "");

  assert.deepEqual(normalizeSplitSizes([3, 1], 2), [75, 25]);
  const eq = normalizeSplitSizes(undefined, 3);
  assert.equal(eq.length, 3);
  assert.ok(Math.abs(eq.reduce((a, b) => a + b, 0) - 100) < 0.02);
  assert.equal(splitDataPath("a/b~c"), "/_host/splits/a~1b~0c");
});
