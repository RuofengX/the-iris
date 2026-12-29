import assert from "node:assert/strict";
import test from "node:test";
import path from "node:path";
import { registerHooks } from "node:module";
import { fileURLToPath } from "node:url";
import { createJiti } from "jiti";
import { RendererState } from "@a2ui/agent";

import { splitInlineA2ui, type InlineSegment } from "./inline-segments.ts";
import {
  compileInlineExpress,
  formatInlineA2uiError,
  normalizeInlineLocalSurfaceId,
} from "./inline-a2ui.ts";
import { irisPromptCatalog } from "./catalog.ts";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const SRC_DIR = path.resolve(HERE, "../..");

// 与 a2ui.test.ts 相同：catalog-react.ts 带 CSS import 与 JSX，Node 单测用 CSS 空模块钩子 + jiti 加载。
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

type LocalMp = {
  getSurface: (id: string) =>
    | {
        id: string;
        dispatchAction: (payload: unknown, sourceId: string) => Promise<void>;
      }
    | undefined;
};

async function loadLocalProcessorFactory() {
  return (await jiti.import("./catalog-react.ts")) as {
    createA2uiMessageProcessor: (
      catalog: unknown,
      handlers?: {
        onAction?: (e: { name: string; context?: Record<string, unknown> }) => void;
        onError?: (m: string) => void;
      }
    ) => LocalMp;
  };
}

function textOnlyText(segments: InlineSegment[]): string {
  return segments.map((s) => (s.kind === "text" ? s.text : "")).join("");
}

test("代码围栏内的 <a2ui> 视为普通示例代码，两种模式都不解析", () => {
  const text = [
    "下面是教程代码：",
    "```ts",
    '<a2ui>\nroot = Text("示例")\n</a2ui>',
    "```",
    "~~~",
    "<a2ui> 未闭合也只是代码",
    "~~~",
    "结尾正文",
  ].join("\n");

  for (const mode of ["preset_compact", "a2ui_responsive"] as const) {
    const segments = splitInlineA2ui(text, mode);
    assert.deepEqual(segments, [{ kind: "text", text }]);
  }

  const mixed = `${text}\n<a2ui>root = Text("真的卡片")</a2ui>`;
  const segs = splitInlineA2ui(mixed, "a2ui_responsive");
  assert.equal(segs.length, 2);
  assert.equal(segs[0].kind, "text");
  assert.equal(segs[1].kind, "a2ui");
});

test("多个内联 <a2ui> 与普通文本前后混合正确分段，dsl 不含外层标签", () => {
  const dslA = 'surface("main")\nroot = Text("A")';
  const dslB = 'root = Text("B")';
  const source = `前文\n<a2ui>${dslA}</a2ui>\n中间\n<a2ui>${dslB}</a2ui>\n后文`;
  const segments = splitInlineA2ui(source, "a2ui_responsive");
  assert.deepEqual(segments, [
    { kind: "text", text: "前文\n" },
    { kind: "a2ui", dsl: dslA },
    { kind: "text", text: "\n中间\n" },
    { kind: "a2ui", dsl: dslB },
    { kind: "text", text: "\n后文" },
  ]);
});

test("流式半截开标签 hold 住、未闭合 <a2ui> 不裸露 DSL，finalize=true 恢复普通文本", () => {
  const partial = splitInlineA2ui("正在说明 <a2u", "a2ui_responsive", false);
  assert.deepEqual(partial, [{ kind: "text", text: "正在说明 " }]);
  assert.deepEqual(splitInlineA2ui("正在说明 <a2u", "a2ui_responsive", true), [
    { kind: "text", text: "正在说明 <a2u" },
  ]);

  // 下一轮补全为完整开标签后，hold 的字符自动归入 a2ui 片段。
  const nextTick = splitInlineA2ui("正在说明 <a2ui>root = Text(\"hel", "a2ui_responsive", false);
  assert.deepEqual(nextTick, [
    { kind: "text", text: "正在说明 " },
    { kind: "a2ui", dsl: 'root = Text("hel', streaming: true },
  ]);
  assert.ok(!textOnlyText(nextTick).includes("<a2ui>"));

  const endedUnclosed = splitInlineA2ui("正文 <a2ui>root = Text(\"半截\"", "a2ui_responsive", true);
  assert.equal(endedUnclosed.length, 2);
  assert.deepEqual(endedUnclosed[1], {
    kind: "a2ui",
    dsl: 'root = Text("半截"',
    streaming: false,
  });
  assert.ok(!textOnlyText(endedUnclosed).includes("<a2ui>"));
  assert.ok(!textOnlyText(endedUnclosed).includes('root = Text'));
});

test("preset_compact 将闭合与未闭合 <a2ui> 折叠为占位片段，不保留 DSL 原文", () => {
  const source = [
    "前段",
    '<a2ui>root = Text("机密一")</a2ui><a2ui>root = Text("机密二")</a2ui>',
    "中段",
    '<a2ui>root = Text("未闭合机密")',
  ].join("\n");
  const segments = splitInlineA2ui(source, "preset_compact", false);
  assert.deepEqual(segments, [
    { kind: "text", text: "前段\n" },
    { kind: "collapsed", count: 2 },
    { kind: "text", text: "\n中段\n" },
    { kind: "collapsed", count: 1 },
  ]);
  const serialized = JSON.stringify(segments);
  assert.ok(!serialized.includes("root ="));
  assert.ok(!serialized.includes("机密"));
});

test("合法 Express 编译与恶意 surface('main') 均被改写为本地卡片 surfaceId，绝不触碰 main", async () => {
  const { createA2uiMessageProcessor } = await loadLocalProcessorFactory();

  const good = compileInlineExpress(
    'surface("card_metrics_custom")\nroot = Column(children=[t])\nt = Text("本地卡片")',
    "inline_card_a"
  );
  assert.equal(good.ok, true);
  if (!good.ok) return;
  assert.equal(good.surfaceId, "inline_card_a");
  for (const msg of good.messages as unknown as Array<Record<string, any>>) {
    const inner = msg.createSurface ?? msg.updateComponents ?? msg.updateDataModel;
    assert.equal(inner.surfaceId, "inline_card_a");
    assert.notEqual(inner.surfaceId, "main");
  }

  // 模型恶意写 surface("main", update=true)：编译器只产 updateComponents，必须自动补齐 createSurface。
  const evil = compileInlineExpress(
    'surface("main", update=true)\nroot = Column(children=[evilT])\nevilT = Text("试图改主工作区")',
    "inline_card_b"
  );
  assert.equal(evil.ok, true);
  if (!evil.ok) return;
  assert.ok(evil.messages.some((m) => Boolean((m as { createSurface?: unknown }).createSurface)));

  const mp = createA2uiMessageProcessor(irisPromptCatalog, {});
  const rs = RendererState.of(mp);
  rs.commit(evil.messages);
  assert.ok(rs.getSurface("inline_card_b"));
  assert.equal(rs.getSurface("main"), undefined);
  assert.equal(mp.getSurface("main"), undefined);
  assert.ok(rs.surfaceIds.every((id) => id !== "main"));

  // 即便调用方误传 localSurfaceId = "main"，也强制落到 inline_* 本地表面。
  assert.notEqual(normalizeInlineLocalSurfaceId("main"), "main");
  const fallbackMain = compileInlineExpress('root = Text("x")', "main");
  assert.equal(fallbackMain.ok, true);
  if (fallbackMain.ok) {
    assert.notEqual(fallbackMain.surfaceId, "main");
  }
});

test("多 surface 内联块合并到同一本地表面，流式 isFinal=false 容忍半截字符串", () => {
  const multi = compileInlineExpress(
    'surface("a")\nroot = Column(children=[x])\nx = Text("一")\nsurface("b")\nroot = Text("二")',
    "inline_merge"
  );
  assert.equal(multi.ok, true);
  if (multi.ok) {
    const creates = multi.messages.filter((m) => (m as { createSurface?: unknown }).createSurface);
    assert.equal(creates.length, 1);
  }

  const partial = compileInlineExpress('root = Column(children=[a])\na = Text("未闭合字符串', "inline_stream", {
    isFinal: false,
  });
  assert.equal(partial.ok, true);
});

test("非法 props、未知组件、deleteSurface 与非白名单/functionCall 动作均安全降级不抛异常", async () => {
  for (const badDsl of [
    'root = Text("x", className="text-red-500")',
    'root = MapView()',
    'bad syntax ===',
    'deleteSurface("main")',
  ]) {
    const result = compileInlineExpress(badDsl, "inline_bad");
    assert.equal(result.ok, false, `应拒绝：${badDsl}`);
    if (!result.ok) {
      assert.ok(result.error.length > 0 && result.error.length <= 1000);
    }
  }
  assert.equal(formatInlineA2uiError(new Error("x".repeat(2000))).length <= 1000, true);

  // 编译出非白名单 Event 后，本地 MessageProcessor 出站白名单拒绝并走 onError，不进 onAction。
  const btnDsl = [
    'root = Column(children=[btn])',
    'btn = Button(child=lbl, action=Event("delete_everything"))',
    'lbl = Text("危险按钮")',
  ].join("\n");
  const compiled = compileInlineExpress(btnDsl, "inline_actions");
  assert.equal(compiled.ok, true);
  if (!compiled.ok) return;

  const { createA2uiMessageProcessor } = await loadLocalProcessorFactory();
  const allowedActions: Array<{ name: string }> = [];
  const errors: string[] = [];
  const mp = createA2uiMessageProcessor(irisPromptCatalog, {
    onAction: (e) => allowedActions.push(e),
    onError: (m) => errors.push(m),
  });
  const rs = RendererState.of(mp);
  rs.commit(compiled.messages);
  const localSurface = mp.getSurface("inline_actions")!;

  await assert.doesNotReject(() =>
    localSurface.dispatchAction({ event: { name: "delete_everything" } }, "btn")
  );
  await assert.doesNotReject(() =>
    localSurface.dispatchAction(
      { functionCall: { call: "openUrl", args: { url: "https://evil.test" } } },
      "btn"
    )
  );
  await assert.doesNotReject(() =>
    localSurface.dispatchAction({ event: { name: "send_message", context: { text: "白名单内消息" } } }, "btn")
  );

  assert.deepEqual(allowedActions.map((a) => a.name), ["send_message"]);
  assert.ok(errors.length >= 1);
});
