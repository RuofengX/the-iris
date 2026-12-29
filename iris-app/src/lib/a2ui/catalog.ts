// Iris 超集 A2UI 纯 schema 目录（不导入 React、CSS 或任何 DOM 副作用模块）。
// 本文件是 14 套皮肤、构建期 prompt 导出与后端 JSON Schema 的唯一真源。
import { z } from "zod";
import { Catalog, spec, type ComponentApi, type FunctionImplementation } from "@a2ui/web_core";
import { CommonSchemas, SYSTEM_FUNCTIONS, type AgentToRendererMessage } from "@a2ui/web_core/v1_0";
import {
  BASIC_FUNCTIONS,
  WeightSchema,
  RowApi,
  ColumnApi,
  ListApi,
  TabsApi,
  DividerApi,
  ButtonApi,
  TextFieldApi,
  CheckBoxApi,
  ChoicePickerApi,
} from "@a2ui/web_core/catalogs/basic/v1";
import { ALLOWED_UI_ACTIONS } from "./actions.ts";
import { A2UI_CATALOG_ID } from "./types.ts";

export { ALLOWED_UI_ACTIONS } from "./actions.ts";
export { A2UI_CATALOG_ID } from "./types.ts";

export const IRIS_THEME_SCHEMA = z.object({}).strict();

const STRICT_LAYOUT_PARENTS = ["Row", "Column", "List", "Split", "StatGroup"];

function strictSchema(shape: z.ZodRawShape) {
  return spec(z.object(shape).strict(), { mixins: [] });
}

const CardSchema = strictSchema({
  child: CommonSchemas.Child.describe("REF:#/$defs/Child|卡片内唯一子组件的 ID；多元素请先用 Column 或 Row 包装。"),
  title: CommonSchemas.DynamicString.optional(),
  weight: WeightSchema.optional(),
});

const TextSchema = strictSchema({
  text: CommonSchemas.DynamicString,
  variant: z.enum(["caption", "body", "title"]).optional(),
  weight: WeightSchema.optional(),
});

const SwitchSchema = spec(
  z
    .object({
      value: CommonSchemas.DynamicBoolean,
      label: CommonSchemas.DynamicString.optional(),
      weight: WeightSchema.optional(),
    })
    .strict(),
  { mixins: [] }
);

const SplitSchema = strictSchema({
  direction: z.enum(["horizontal", "vertical"]).optional(),
  children: CommonSchemas.ChildList,
  sizes: z.union([z.array(z.number()), CommonSchemas.DataBinding]).optional(),
  weight: WeightSchema.optional(),
});

// ConversationView / MessageStreamView 不接受 conversation_id 等身份参数，会话身份只能来自当前窗口上下文。
const STREAM_FIELDS = {
  layout: z.enum(["bubble", "compact", "card", "log"]).optional(),
  showTools: z.boolean().optional(),
  showReasoning: z.boolean().optional(),
  showTimestamps: z.boolean().optional(),
  compactTools: z.boolean().optional(),
  headerText: z.string().max(120).optional(),
  emptyText: z.string().max(200).optional(),
  weight: WeightSchema.optional(),
};

const ConversationViewSchema = strictSchema({ ...STREAM_FIELDS });

const MessageStreamViewSchema = strictSchema({ ...STREAM_FIELDS });

const SidebarViewSchema = strictSchema({
  width: z.number().int().min(160).max(720).optional(),
  weight: WeightSchema.optional(),
});

const ComposerViewSchema = strictSchema({
  placeholder: z.string().max(200).optional(),
  weight: WeightSchema.optional().describe("输入框固定自然高度，weight 会被忽略"),
});

const SHELL_PARENTS = ["Row", "Column", "List", "Card", "Tabs", "Split", "StatGroup", "Surface"];

const BrowserViewSchema = strictSchema({
  instanceId: z.string().optional(),
  weight: WeightSchema.optional(),
});

const StatGroupSchema = strictSchema({
  children: CommonSchemas.ChildList,
  weight: WeightSchema.optional(),
});

const StatSchema = strictSchema({
  label: CommonSchemas.DynamicString,
  value: CommonSchemas.DynamicString,
  trend: z.enum(["up", "down", "flat"]).optional(),
  deltaText: CommonSchemas.DynamicString.optional(),
  weight: WeightSchema.optional(),
});

const TrendSchema = strictSchema({
  kind: z.enum(["line", "bar"]).optional(),
  label: CommonSchemas.DynamicString.optional(),
  points: z.union([z.array(z.number()), CommonSchemas.DataBinding]),
  maxPoints: z.number().int().positive().optional(),
  weight: WeightSchema.optional(),
});

const StepItemSchema = spec(
  z
    .object({
      title: z.string(),
      status: z.enum(["pending", "running", "done", "error"]).optional(),
      detail: z.string().optional(),
    })
    .strict(),
  { closure: "additionalProperties" }
);

const StepListSchema = strictSchema({
  items: z.union([z.array(StepItemSchema), CommonSchemas.DataBinding]),
  weight: WeightSchema.optional(),
});

const TableColumnSchema = spec(
  z
    .object({
      key: z.string(),
      label: z.string(),
    })
    .strict(),
  { closure: "additionalProperties" }
);

const DataTableSchema = strictSchema({
  columns: z.array(TableColumnSchema).min(1),
  rows: z.union([
    z.array(z.record(z.string(), z.union([z.string(), z.number(), z.boolean(), z.null()]))),
    CommonSchemas.DataBinding,
  ]),
  weight: WeightSchema.optional(),
});

const BadgeSchema = strictSchema({
  text: CommonSchemas.DynamicString,
  tone: z.enum(["neutral", "primary", "success", "warning", "error"]).optional(),
  weight: WeightSchema.optional(),
});

export const IRIS_COMPONENT_APIS: readonly ComponentApi[] = [
  { ...RowApi, allowedParents: [...STRICT_LAYOUT_PARENTS, "Card", "Tabs", "Surface"] },
  { ...ColumnApi, allowedParents: [...STRICT_LAYOUT_PARENTS, "Card", "Tabs", "Surface"] },
  { ...ListApi, allowedParents: [...STRICT_LAYOUT_PARENTS, "Card", "Tabs", "Surface"] },
  { name: "Card", schema: CardSchema, allowedParents: [...STRICT_LAYOUT_PARENTS, "Card", "Tabs", "Surface"] },
  { name: "Text", schema: TextSchema },
  { ...ButtonApi, allowedParents: [...STRICT_LAYOUT_PARENTS, "Card", "Tabs", "Surface"] },
  { ...TextFieldApi, allowedParents: [...STRICT_LAYOUT_PARENTS, "Card", "Tabs", "Surface"] },
  { ...CheckBoxApi, allowedParents: [...STRICT_LAYOUT_PARENTS, "Card", "Tabs", "Surface"] },
  { name: "Switch", schema: SwitchSchema, allowedParents: [...STRICT_LAYOUT_PARENTS, "Card", "Tabs", "Surface"] },
  { ...ChoicePickerApi, allowedParents: [...STRICT_LAYOUT_PARENTS, "Card", "Tabs", "Surface"] },
  { ...DividerApi, allowedParents: [...STRICT_LAYOUT_PARENTS, "Card", "Tabs", "Surface"] },
  { name: "Tabs", schema: TabsApi.schema, allowedParents: [...STRICT_LAYOUT_PARENTS, "Card", "Surface"] },
  {
    name: "Split",
    schema: SplitSchema,
    allowedParents: ["Row", "Column", "List", "Card", "Tabs", "Split", "Surface"],
  },
  {
    name: "ConversationView",
    schema: ConversationViewSchema,
    allowedParents: SHELL_PARENTS,
  },
  {
    name: "MessageStreamView",
    schema: MessageStreamViewSchema,
    allowedParents: SHELL_PARENTS,
  },
  {
    name: "SidebarView",
    schema: SidebarViewSchema,
    allowedParents: SHELL_PARENTS,
  },
  {
    name: "ComposerView",
    schema: ComposerViewSchema,
    allowedParents: SHELL_PARENTS,
  },
  {
    name: "BrowserView",
    schema: BrowserViewSchema,
    allowedParents: ["Row", "Column", "List", "Card", "Tabs", "Split", "Surface"],
  },
  { name: "StatGroup", schema: StatGroupSchema, allowedParents: [...STRICT_LAYOUT_PARENTS, "Card", "Tabs", "Surface"] },
  { name: "Stat", schema: StatSchema, allowedParents: ["StatGroup", ...STRICT_LAYOUT_PARENTS, "Card", "Tabs"] },
  { name: "Trend", schema: TrendSchema, allowedParents: [...STRICT_LAYOUT_PARENTS, "Card", "Tabs", "StatGroup"] },
  { name: "StepList", schema: StepListSchema, allowedParents: [...STRICT_LAYOUT_PARENTS, "Card", "Tabs"] },
  { name: "DataTable", schema: DataTableSchema, allowedParents: [...STRICT_LAYOUT_PARENTS, "Card", "Tabs"] },
  { name: "Badge", schema: BadgeSchema, allowedParents: [...STRICT_LAYOUT_PARENTS, "Card", "Tabs", "Row", "List"] },
];

const ALLOWED_FUNCTION_NAMES = new Set([
  "required",
  "regex",
  "length",
  "numeric",
  "email",
  "formatString",
  "formatNumber",
  "and",
  "or",
  "not",
]);

export const IRIS_FUNCTION_IMPLEMENTATIONS: readonly FunctionImplementation[] = [
  ...BASIC_FUNCTIONS.filter((fn) => ALLOWED_FUNCTION_NAMES.has(fn.name)),
  ...SYSTEM_FUNCTIONS,
];

export const IRIS_CATALOG_INSTRUCTIONS = [
  "本目录为 Iris 主工作区超集目录（协议 v1.0），目录 ID 固定为 `" + A2UI_CATALOG_ID + "`，皮肤与配色由宿主当前二级风格统一决定。",
  "",
  "### Iris 硬规则",
  "1. **禁止样式注入**：任何组件都禁止传 `className`、`style`、`html`、`color`、`background`、`fontSize`、`fontFamily`、`borderRadius`、`theme` 等样式或颜色属性；也不要传 `theme` 给 `createSurface`。主题色、字体与圆角由宿主二级风格统一决定，模型只负责组件排列组合与内容。",
  "2. **子组件引用与列表**：`children` 子列表一律写 `[a, b]` 方括号（元素为组件变量或已定义的 ID 字符串）；子组件先赋值成变量再放进列表。`Card` 用 `child`（单子组件，多个元素先用 `Column`/`Row` 包一层），`Tabs` 用 `tabs=[{title: ..., child: ...}, ...]`。",
  '3. **表面与工作区更新**：修改主工作区请用 **`ui_update` 工具**提交 v1.0 JSON `messages`（消息 `surfaceId` 必须为 `"main"`，禁 `deleteSurface`、禁 `callRendererFunction`）。`main` 画板除标题栏外全部开放编辑，包含左侧会话栏、对话流和输入框；可达组件树中**必须始终至少保留一个 `MessageStreamView`（或 `ConversationView`）与至少一个 `ComposerView`**（保证用户能看对话也能输入）。在 `ui_update` 的 JSON `messages` 里，大改布局推荐直接提交一条 **`createSurface`**（带 `surfaceId:"main"`、`catalogId` 与完整 `components`/`dataModel`）一次性全量替换整棵画板树（宿主会自动清理孤儿并广播增量），小改则用 `updateComponents` 增量更新。普通回复正文里的 `<a2ui>...</a2ui>` 内联片段请新建独立卡片表面：`surface("card_<唯一后缀>")`（例如 `surface("card_build_1")`）并写自己的 `root = ...`，不要在正文内联块里覆盖主工作区 `main`。若写 `main` 的更新 Express 供工具或说明使用，`surface("main", update=true)` 必须放在所有 `$/...` 赋值语句**之前**。',
  '4. **动作白名单**：`Button.action` 只能写 `Event("send_message", {text: ...}, userMessage=...)`、`Event("switch_conversation", {conversation_id: ...})`、`Event("open_settings")` 或 `Event("open_tools")`。禁止 `functionCall` 动作、禁止调用 `openUrl`、禁止链接跳转。函数表达式只可用 `required`/`regex`/`length`/`numeric`/`email`/`formatString`/`formatNumber`/`and`/`or`/`not` 与系统 `@index`。',
  '5. **组件与布局约定**：`Text` 的 `variant` 支持 `\"caption\"`（辅助小字）、`\"body\"`（正文，默认）、`\"title\"`（标题，超集扩展值）。`Row`/`Column` 的对齐参数取值如 `\"start\"`、`\"center\"`、`\"end\"`、`\"spaceBetween\"`（驼峰，非连字符）。`Row` 始终单行不换行，多栏宽度请用 `weight` 按比例分配（`weight` 是剩余空间分配比例而非内容宽度；需要伸展占满剩余空间的列/卡片请显式传 `weight`）。`Button` 用 `child` 传文本子组件 ID（如 `lbl = Text(\"发送\")` 后 `Button(child=lbl, action=...)`），可选位置参数用关键字参数或 `_` 跳过。',
  "6. **数据绑定**：双向输入组件（`TextField`、`CheckBox`、`Switch`、`ChoicePicker`）的 `value` 用 `$/路径` 绑定到 `dataModel`（如 `value=$/form/name`），其中 `ChoicePicker.value` 是字符串数组路径（单选也存长度为 1 的数组）。`Trend.points` 为数值数组或 `$/路径`，`StepList.items` 为步骤数组或 `$/路径`，`DataTable.rows` 为对象数组或 `$/路径`（最多展示前 200 行）。`Split` 可不传 `sizes`，宿主默认读写 `dataModel` 的 `/_host/splits/\u003c组件id\u003e`。",
  '7. **全画板宿主组件**：顶栏（标题栏）永久固定，不在 `main` 树中。`main` 画板包含三个画布宿主组件：`SidebarView`（左侧会话列表与归档导航，可选 `width` 160..=720）、`MessageStreamView`（对话消息流，自动占满所在方向的剩余空间并在内部滚动；支持 `layout` 为 `\"bubble\"`/`\"compact\"`/`\"card\"`/`\"log\"`、`showTools`、`showReasoning`、`showTimestamps`、`compactTools`、`headerText`、`emptyText`；待审批工具卡始终展示不可隐藏）与 `ComposerView`（输入框，可选 `placeholder`；固定自然高度、传 `weight` 无效，直接作为纵向 Column 的末位子组件即可，不要包进 Card）。三者都不接受会话 id 等身份参数，会话身份来自当前窗口；`ConversationView` 为旧别名，等价于 `MessageStreamView`；`BrowserView` 可选 `instanceId`。',
  '8. **默认简陋态与手动装修**：默认 `main` 是未经模型装修的极简骨架：`Row(children=[sidebar, mainCol])`，其中 `mainCol = Column(children=[stream, composer])`。切到 A2UI 时不会自动调模型生成样式。只有当用户明确要求装修/美化/调整界面，或消息里带「【界面装修请求】」时，才调用 `ui_update` 调整 `main` 的布局与组件组合；日常执行任务时不要擅自大改主画板。',
].join("\n");

export const irisPromptCatalog: Catalog<ComponentApi> = new Catalog<ComponentApi>(
  A2UI_CATALOG_ID,
  "1.0",
  [...IRIS_COMPONENT_APIS],
  [...IRIS_FUNCTION_IMPLEMENTATIONS],
  IRIS_THEME_SCHEMA,
  IRIS_CATALOG_INSTRUCTIONS
);

export const A2UI_LAYOUT_EXAMPLES: string[] = [
  // 示例 1：全画板装修布局（保留侧栏 SidebarView、消息流 MessageStreamView 与输入框 ComposerView，加右侧概览栏）。
  [
    'surface("main", update=true)',
    'root = Row(children=[sidebar, mainCol, sideInfo], justify="start", align="stretch")',
    'sidebar = SidebarView(width=272)',
    'mainCol = Column(children=[stream, composer], justify="start", align="stretch", weight=3)',
    'stream = MessageStreamView(layout="bubble", headerText="当前任务对话")',
    'composer = ComposerView(placeholder="输入指令或描述下一步任务…")',
    'sideInfo = Column(children=[kpiCard, openBtn], weight=1)',
    'kpiCard = Card(child=kpiBody, title="执行概览")',
    "kpiBody = Column(children=[kpiStat, kpiTrend])",
    'kpiStat = Stat(label="测试通过率", value="98.4%", trend="up", deltaText="较上周 +1.2%")',
    'kpiTrend = Trend(kind="line", label="近 14 次构建趋势", points=[92, 94, 93, 96, 95, 97, 98, 98.4])',
    'openBtn = Button(child=openLbl, variant="primary", action=Event("send_message", {text: "请分析执行概览并给出下一步建议"}, userMessage="分析执行概览"))',
    'openLbl = Text("分析执行概览")',
  ].join("\n"),
  // 示例 2：正文内联指标看板（StatGroup、StepList、DataTable 与 Badge）。
  [
    'surface("card_metrics_1")',
    'root = Column(children=[title, stats, steps, table, badgeRow])',
    'title = Text("发布检查进度", variant="title")',
    "stats = StatGroup(children=[s1, s2, s3])",
    's1 = Stat(label="已用时长", value="4m 12s")',
    's2 = Stat(label="通过用例", value="128", trend="up", deltaText="全部通过")',
    's3 = Stat(label="剩余风险", value="低", trend="flat")',
    'steps = StepList(items=[{title: "拉取变更", status: "done"}, {title: "运行测试", status: "running", detail: "128 项用例执行中"}, {title: "生成报告", status: "pending"}])',
    'table = DataTable(columns=[{key: "module", label: "模块"}, {key: "status", label: "状态"}], rows=[{module: "core", status: "通过"}, {module: "infer", status: "通过"}, {module: "desktop", status: "进行中"}])',
    'badgeRow = Row(children=[badge], justify="end", align="center")',
    'badge = Badge(text="全部离线校验", tone="success")',
  ].join("\n"),
  // 示例 3：表单与多选项卡（Tabs、TextField、ChoicePicker、CheckBox、Switch、Divider）。
  [
    'surface("card_form_1")',
    'root = Card(child=tabs, title="运行参数")',
    'tabs = Tabs(tabs=[{title: "基本", child: baseCol}, {title: "开关", child: swCol}])',
    'baseCol = Column(children=[nameField, modePicker, div1, submitBtn])',
    'nameField = TextField(label="任务名称", value=$/form/name, placeholder="输入任务名称")',
    'modePicker = ChoicePicker(label="执行模式", options=[{label: "标准模式", value: "standard"}, {label: "快速模式", value: "fast"}], value=$/form/mode)',
    'div1 = Divider(axis="horizontal")',
    'submitBtn = Button(child=submitLbl, variant="primary", action=Event("send_message", {text: $/form/name}, userMessage="按当前参数运行任务"))',
    'submitLbl = Text("确认运行")',
    'swCol = Column(children=[autoCheck, notifySwitch, toolsBtn])',
    'autoCheck = CheckBox(label="自动确认低风险步骤", value=$/form/auto)',
    'notifySwitch = Switch(label="完成后提醒", value=$/form/notify)',
    'toolsBtn = Button(child=toolsLbl, action=Event("open_tools"))',
    'toolsLbl = Text("打开工具策略")',
  ].join("\n"),
  // 示例 4：紧凑日志式对话流与纵向浏览器分栏（MessageStreamView、BrowserView、switch_conversation）。
  [
    'surface("card_browser_1")',
    'root = Column(children=[switchBtn, split])',
    'switchBtn = Button(child=swLbl, action=Event("switch_conversation", {conversation_id: "ctx_build_main"}))',
    'swLbl = Text("切到构建会话")',
    'split = Split(direction="vertical", sizes=[55, 45], children=[chatBox, webBox])',
    'chatBox = MessageStreamView(layout="compact", showTools=false, compactTools=true, emptyText="暂无对话消息")',
    'webBox = Card(child=webCol, title="预览面板")',
    'webCol = Column(children=[browser, barTrend])',
    'browser = BrowserView()',
    'barTrend = Trend(kind="bar", label="每分钟请求数", points=[12, 18, 15, 22, 30, 26], maxPoints=24)',
  ].join("\n"),
];

export const DEFAULT_WORKSPACE_COMPONENTS = [
  { id: "root", component: "Row", children: ["sidebar", "conversation"] },
  { id: "sidebar", component: "SidebarView" },
  { id: "conversation", component: "Column", children: ["stream", "composer"], weight: 1 },
  { id: "stream", component: "MessageStreamView", weight: 1 },
  { id: "composer", component: "ComposerView" },
];

export function buildDefaultWorkspaceSnapshot(): AgentToRendererMessage[] {
  return [
    {
      version: "1.0",
      createSurface: {
        surfaceId: "main",
        catalogId: A2UI_CATALOG_ID,
        components: DEFAULT_WORKSPACE_COMPONENTS.map((c) => ({ ...c })),
        dataModel: {},
      },
    } as AgentToRendererMessage,
  ];
}
