#!/usr/bin/env node
// 构建期导出 Iris A2UI Express 提示词与自包含 Draft 2020-12 消息信封 + 组件 props JSON Schema。
// 纯 Node 22+ 运行（原生 strip-types 加载 .ts 目录源），无需运行时 Node 或额外 devDependencies。

import { mkdir, writeFile } from "node:fs/promises";
import { createHash } from "node:crypto";
import path from "node:path";
import { fileURLToPath } from "node:url";
import assert from "node:assert/strict";
import { Catalog, MessageProcessor, STRICT_VALIDATION } from "@a2ui/web_core";
import { RendererState, A2uiRequestProcessor, ExpressFormatFactory } from "@a2ui/agent";
import {
  A2UI_CATALOG_ID,
  A2UI_LAYOUT_EXAMPLES,
  buildDefaultWorkspaceSnapshot,
  irisPromptCatalog,
} from "../src/lib/a2ui/catalog.ts";
import { BRIDGE_SCRIPT } from "../src/lib/generative-ui.ts";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "../..");
const PROMPT_OUT = path.join(REPO_ROOT, "crates/desktop/assets/a2ui-express-prompt.md");
const SCHEMA_OUT = path.join(REPO_ROOT, "crates/desktop/schemas/a2ui-catalog.schema.json");
const BRIDGE_HASH_OUT = path.join(REPO_ROOT, "crates/desktop/assets/card-bridge-script-hash.txt");
const PROMPT_MAX_BYTES = 64 * 1024;

function rewriteRefs(node) {
  if (Array.isArray(node)) {
    return node.map(rewriteRefs);
  }
  if (node && typeof node === "object") {
    const out = {};
    for (const [key, value] of Object.entries(node)) {
      if (key === "$ref" && typeof value === "string") {
        out[key] = value
          .replace(/^#\/components\//, "#/$defs/IrisComp_")
          .replace(/^#\/functions\//, "#/$defs/IrisFn_");
      } else {
        out[key] = rewriteRefs(value);
      }
    }
    return out;
  }
  return node;
}

function resolveLocalPointer(rootDoc, ref) {
  assert.ok(ref.startsWith("#/"), `只允许本地 #/ 引用: ${ref}`);
  const tokens = ref
    .slice(2)
    .split("/")
    .map((token) => token.replace(/~1/g, "/").replace(/~0/g, "~"));
  let cursor = rootDoc;
  for (const token of tokens) {
    assert.ok(
      cursor !== null && typeof cursor === "object" && token in cursor,
      `导出的 JSON Schema 含悬空 $ref: ${ref}`
    );
    cursor = cursor[token];
  }
  return cursor;
}

function buildMergedCatalogSchema() {
  const vs = rewriteRefs(JSON.parse(JSON.stringify(irisPromptCatalog.validationSchema)));

  // 顶层组件定义关闭 additionalProperties，显式拒绝 className/style/color/theme 等额外属性。
  // 组件与函数分别扁平放到 $defs 的 IrisComp_<name> / IrisFn_<name> 键下：
  // 若把 components/functions 映射对象直接塞进 $defs，Draft 2020-12 会把它们当子 schema 做元校验，
  // 函数名如 `required` 会撞上同名关键字（值是对象而非数组）导致 jsonschema 编译失败。
  const closedComponents = {};
  for (const [name, def] of Object.entries(vs.components ?? {})) {
    const copy = { ...def, additionalProperties: false };
    delete copy.allowedParents;
    closedComponents[`IrisComp_${name}`] = copy;
  }
  const closedFunctions = {};
  for (const [name, def] of Object.entries(vs.functions ?? {})) {
    closedFunctions[`IrisFn_${name}`] = def;
  }

  const { components: _rawComponents, functions: _rawFunctions, ...defsSource } = vs;
  const $defs = {
    ...defsSource.$defs,
    ...closedComponents,
    ...closedFunctions,
    IrisComponentsList: {
      type: "array",
      items: { $ref: "#/$defs/anyComponent" },
    },
    IrisCreateSurfaceMessage: {
      type: "object",
      description: "A2UI v1.0 createSurface（仅允许主工作区 main，禁 theme，catalogId 缺省由宿主补齐）",
      properties: {
        version: { const: "1.0" },
        createSurface: {
          type: "object",
          properties: {
            surfaceId: { type: "string", const: "main" },
            catalogId: { type: "string", const: A2UI_CATALOG_ID },
            sendDataModel: { type: "boolean" },
            components: { $ref: "#/$defs/IrisComponentsList" },
            dataModel: { type: "object", additionalProperties: true },
          },
          required: ["surfaceId"],
          additionalProperties: false,
        },
      },
      required: ["version", "createSurface"],
      additionalProperties: false,
    },
    IrisUpdateComponentsMessage: {
      type: "object",
      description: "A2UI v1.0 updateComponents（仅允许 surfaceId=main）",
      properties: {
        version: { const: "1.0" },
        updateComponents: {
          type: "object",
          properties: {
            surfaceId: { type: "string", const: "main" },
            components: { $ref: "#/$defs/IrisComponentsList" },
          },
          required: ["surfaceId", "components"],
          additionalProperties: false,
        },
      },
      required: ["version", "updateComponents"],
      additionalProperties: false,
    },
    IrisUpdateDataModelMessage: {
      type: "object",
      description: "A2UI v1.0 updateDataModel（仅允许 surfaceId=main）",
      properties: {
        version: { const: "1.0" },
        updateDataModel: {
          type: "object",
          properties: {
            surfaceId: { type: "string", const: "main" },
            path: { type: "string" },
            value: true,
          },
          required: ["surfaceId", "value"],
          additionalProperties: false,
        },
      },
      required: ["version", "updateDataModel"],
      additionalProperties: false,
    },
  };

  // 若 anyFunction 引用了未在 $defs 中的函数定义则直接去掉该引用；为空时删除 anyFunction，
  // 绝不输出空 oneOf/anyOf（Draft 2020-12 要求非空数组）。
  if ($defs.anyFunction) {
    const fnRefs = (Array.isArray($defs.anyFunction.oneOf) ? $defs.anyFunction.oneOf : []).filter(
      (item) => {
        if (typeof item?.$ref !== "string") return false;
        try {
          resolveLocalPointer({ $defs }, item.$ref);
          return true;
        } catch {
          return false;
        }
      }
    );
    if (fnRefs.length > 0) {
      $defs.anyFunction = { ...$defs.anyFunction, oneOf: fnRefs };
    } else {
      delete $defs.anyFunction;
    }
  }

  const schema = {
    $schema: "https://json-schema.org/draft/2020-12/schema",
    $id: A2UI_CATALOG_ID,
    title: "Iris A2UI v1.0 Workspace Message Envelope Schema",
    description:
      "合并 v1.0 agent_to_renderer 信封与 Iris 超集组件 props 校验；surfaceId 限 main，禁 createSurface.theme 与组件 className 等注入属性。树不变量（至少一个 ConversationView、动作白名单、禁 deleteSurface）由 WorkspaceStore 复核。",
    type: "object",
    oneOf: [
      { $ref: "#/$defs/IrisCreateSurfaceMessage" },
      { $ref: "#/$defs/IrisUpdateComponentsMessage" },
      { $ref: "#/$defs/IrisUpdateDataModelMessage" },
    ],
    $defs,
  };

  // 自检 1：所有 $ref 全为本地指针且全部可解析。
  const walkRefs = (node, visit) => {
    if (Array.isArray(node)) {
      node.forEach((item) => walkRefs(item, visit));
      return;
    }
    if (!node || typeof node !== "object") return;
    if (typeof node.$ref === "string") visit(node.$ref);
    for (const value of Object.values(node)) walkRefs(value, visit);
  };
  walkRefs(schema, (ref) => {
    assert.ok(ref.startsWith("#/"), `非本地 $ref: ${ref}`);
    assert.ok(!ref.startsWith("http"), `含远程 $ref: ${ref}`);
    resolveLocalPointer(schema, ref);
  });

  // 自检 2：组合关键字 oneOf/anyOf/allOf 若存在必须非空；$defs 不直接嵌非 schema 的映射表。
  const walkKeywords = (node, pathLabel = "#") => {
    if (Array.isArray(node)) {
      node.forEach((item, idx) => walkKeywords(item, `${pathLabel}[${idx}]`));
      return;
    }
    if (!node || typeof node !== "object") return;
    for (const kw of ["oneOf", "anyOf", "allOf"]) {
      if (kw in node) {
        assert.ok(Array.isArray(node[kw]) && node[kw].length > 0, `${pathLabel}.${kw} 必须为非空数组`);
      }
    }
    for (const [k, v] of Object.entries(node)) walkKeywords(v, `${pathLabel}.${k}`);
  };
  walkKeywords(schema);
  assert.ok(!("components" in $defs) && !("functions" in $defs), "$defs 内不得嵌套 components/functions 映射表");
  return schema;
}

function buildPromptMarkdown() {
  // A2uiRequestProcessor 0.4.1 的 examples 参数按 catalog.id 键索引。
  const examplesByCatalog = {
    [A2UI_CATALOG_ID]: A2UI_LAYOUT_EXAMPLES.map((dsl) => `<a2ui>\n${dsl}\n</a2ui>`).join("\n\n"),
  };
  const processor = new A2uiRequestProcessor(
    [irisPromptCatalog],
    examplesByCatalog,
    new ExpressFormatFactory({
      allowedMessages: ["createSurface", "updateComponents", "updateDataModel"],
    })
  );

  const header = [
    "# Iris A2UI Express 界面生成规范",
    "",
    `目录 ID（catalogId）固定为 \`${A2UI_CATALOG_ID}\`，协议版本 \`"1.0"\`。`,
    "",
    "## 主工作区与内联卡片边界（先读这里）",
    "",
    `1. **主工作区 \`main\`**：只允许通过 \`ui_update\` 工具提交 v1.0 JSON \`messages\` 修改，消息键只可用 \`createSurface\` / \`updateComponents\` / \`updateDataModel\`（禁 \`deleteSurface\`、禁 \`callRendererFunction\`），内层 \`surfaceId\` 一律为 \`"main"\`，\`createSurface\` 不传 \`theme\`。每次更新后可达树必须至少保留一个 \`ConversationView()\`。`,
    `2. **回复正文内联卡片**：在普通回复里输出 \`<a2ui\u003e...\u003c/a2ui\u003e\` 时，一律新建独立卡片表面（\`surface("card_\u003c唯一后缀\u003e")\` 开头并写 \`root = ...\`），例如 \`surface("card_chart_1")\`。内联块绝不写入 \`mp_workspace\` 主工作区。`,
    `3. **若你在构造 \`ui_update\` 的 Express 参考片段**：\`surface("main", update=true)\` 必须写在所有 \`$/...\` 赋值之前；对已存在的 \`main\` 写不带 \`update=true\` 的 \`root = ...\` 会因重复新建表面而失败。`,
    `4. **视觉由宿主决定**：禁止输出 \`className\`、\`style\`、\`color\`、\`fontFamily\`、\`fontSize\`、\`borderRadius\` 或 \`theme\` 等样式字段，也不要修改顶栏/侧栏/底部输入框等全局外壳。配色、圆角、密度与字体完全由宿主当前 14 选 1 的二级皮肤决定。`,
    `5. **超集要点**：\`Text\` 的 \`variant\` 额外支持 \`"title"\`（除 \`caption\`/\`body\` 外）；动作只允许 \`Event("send_message", ...)\`、\`Event("switch_conversation", ...)\`、\`Event("open_settings")\`、\`Event("open_tools")\`。`,
    "",
    "---",
    "",
  ].join("\n");

  return `${header}${processor.promptSnippet}\n`;
}

function assertSchemaStructureGuards(schema) {
  // 直接核对导出 JSON Schema 的关键约束字段，确保 Rust jsonschema 编译时拒绝对应错误。
  const csInner = schema.$defs.IrisCreateSurfaceMessage.properties.createSurface;
  assert.equal(csInner.additionalProperties, false);
  assert.ok(!("theme" in csInner.properties), "createSurface 不得声明 theme");
  assert.equal(csInner.properties.surfaceId.const, "main");

  for (const [key, comp] of Object.entries(schema.$defs)) {
    if (!key.startsWith("IrisComp_")) continue;
    const name = key.slice("IrisComp_".length);
    assert.equal(comp.additionalProperties, false, `${name} 必须 additionalProperties=false`);
    assert.ok(!( "className" in comp.properties), `${name} 不得声明 className`);
    assert.ok(!( "theme" in comp.properties), `${name} 不得声明 theme`);
    assert.equal(comp.properties.component.const, name);
  }
}

async function runSelfChecks(schema) {
  assertSchemaStructureGuards(schema);

  // 自检 2：用真实 MessageProcessor + STRICT_VALIDATION + RendererState 交叉验证正例/反例消息行为。
  const makeMp = () => {
    const mp = new MessageProcessor([irisPromptCatalog], undefined, {
      version: "1.0",
      validationConfig: STRICT_VALIDATION,
    });
    return { mp, rs: RendererState.of(mp) };
  };

  // 正例：createSurface 完整快照、updateComponents、updateDataModel。
  const { rs } = makeMp();
  const snapshot = buildDefaultWorkspaceSnapshot();
  assert.doesNotThrow(() => rs.apply(snapshot), "默认 createSurface 快照必须通过运行时校验");
  assert.doesNotThrow(
    () =>
      rs.apply({
        version: "1.0",
        updateComponents: {
          surfaceId: "main",
          components: [{ id: "root", component: "Column", children: ["conversation"] }, { id: "conversation", component: "ConversationView" }],
        },
      }),
    "合法 updateComponents 必须通过"
  );
  assert.doesNotThrow(
    () =>
      rs.apply({
        version: "1.0",
        updateDataModel: { surfaceId: "main", path: "/form/name", value: "demo" },
      }),
    "合法 updateDataModel 必须通过"
  );

  // 反例：含 className 的组件 props 必须被 MessageProcessor 拒绝。
  const badClass = makeMp();
  assert.throws(() =>
    badClass.rs.apply({
      version: "1.0",
      createSurface: {
        surfaceId: "main",
        catalogId: A2UI_CATALOG_ID,
        components: [{ id: "root", component: "ConversationView", className: "text-red-500" }],
      },
    })
  , "含 className 的 props 必须被 STRICT_VALIDATION 拒绝");

  // 反例：未知组件名必须被拒。
  const badComp = makeMp();
  assert.throws(() =>
    badComp.rs.apply({
      version: "1.0",
      createSurface: {
        surfaceId: "main",
        catalogId: A2UI_CATALOG_ID,
        components: [{ id: "root", component: "MapView" }],
      },
    })
  , "未知组件 MapView 必须被拒");

  // 反例：themeSchema 为 strict 空对象，任何 theme 键在组件/主题校验中被拒。
  assert.equal(irisPromptCatalog.themeSchema.safeParse({ accent: "red" }).success, false);
  assert.equal(irisPromptCatalog.themeSchema.safeParse({}).success, true);

  // 自检 3：每个 Express few-shot 示例都能编译并应用到 RendererState（main 示例基于已存在的画板增量更新）。
  const rp = new A2uiRequestProcessor(
    [irisPromptCatalog],
    { [A2UI_CATALOG_ID]: A2UI_LAYOUT_EXAMPLES.join("\n") },
    new ExpressFormatFactory()
  );
  for (let i = 0; i < A2UI_LAYOUT_EXAMPLES.length; i += 1) {
    const { rs: exampleRs } = makeMp();
    exampleRs.apply({
      version: "1.0",
      createSurface: {
        surfaceId: "main",
        catalogId: A2UI_CATALOG_ID,
        components: [{ id: "root", component: "Column", children: [] }],
        dataModel: {},
      },
    });
    const parts = rp.parseResponse(`<a2ui>\n${A2UI_LAYOUT_EXAMPLES[i]}\n</a2ui>`, { state: exampleRs });
    assert.ok(parts.some((p) => p.type === "a2ui"), `示例 ${i} 必须产出 A2UI 片段`);
  }

  // 所有 schema 顶层与 $defs 都是纯 JSON 值。
  assert.doesNotThrow(() => JSON.stringify(schema));
}

async function main() {
  const schema = buildMergedCatalogSchema();
  await runSelfChecks(schema);

  const promptMarkdown = buildPromptMarkdown();
  const promptBytes = Buffer.byteLength(promptMarkdown, "utf8");
  assert.ok(promptBytes <= PROMPT_MAX_BYTES, `提示词超出 64KB: ${promptBytes} 字节`);

  const schemaJson = JSON.stringify(schema, null, 2) + "\n";
  // 除 $schema 声明外不允许任何 http 外链。
  const schemaWithoutRootSchema = JSON.stringify({ ...schema, $schema: undefined });
  assert.ok(!schemaWithoutRootSchema.includes('"$ref":"http'), "schema 含外部 $ref");
  assert.ok(!schemaWithoutRootSchema.includes("common_types.json"), "schema 残留 common_types.json 外部引用");

  await mkdir(path.dirname(PROMPT_OUT), { recursive: true });
  await mkdir(path.dirname(SCHEMA_OUT), { recursive: true });
  await writeFile(PROMPT_OUT, promptMarkdown, "utf8");
  await writeFile(SCHEMA_OUT, schemaJson, "utf8");

  // 父页严格 CSP（script-src 'self'）会由 srcdoc iframe 继承：把官方固定桥接脚本的精确 SHA-256
  // 作为唯一内联脚本来源放行，沙箱内模型自写的其他 <script> 仍被拦截。脚本与哈希同源导出防漂移。
  const bridgeHash =
    "'sha256-" + createHash("sha256").update(BRIDGE_SCRIPT, "utf8").digest("base64") + "'";
  await writeFile(BRIDGE_HASH_OUT, bridgeHash + "\n", "utf8");
  console.log(`已导出 ${BRIDGE_HASH_OUT}（${bridgeHash}）`);

  console.log(`已导出 ${PROMPT_OUT}（${promptBytes} 字节）`);
  console.log(`已导出 ${SCHEMA_OUT}（${Buffer.byteLength(schemaJson, "utf8")} 字节）`);
  assert.ok(irisPromptCatalog instanceof Catalog);
}

main().catch((err) => {
  console.error(err);
  process.exitCode = 1;
});
