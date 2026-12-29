# Iris A2UI Express 界面生成规范

目录 ID（catalogId）固定为 `https://iris.local/catalogs/iris-main/v1/catalog.json`，协议版本 `"1.0"`。

## 主工作区与内联卡片边界（先读这里）

1. **主工作区 `main`**：只允许通过 `ui_update` 工具提交 v1.0 JSON `messages` 修改，消息键只可用 `createSurface` / `updateComponents` / `updateDataModel`（禁 `deleteSurface`、禁 `callRendererFunction`），内层 `surfaceId` 一律为 `"main"`，`createSurface` 不传 `theme`。每次更新后可达树必须至少保留一个 `ConversationView()`。
2. **回复正文内联卡片**：在普通回复里输出 `<a2ui>...</a2ui>` 时，一律新建独立卡片表面（`surface("card_<唯一后缀>")` 开头并写 `root = ...`），例如 `surface("card_chart_1")`。内联块绝不写入 `mp_workspace` 主工作区。
3. **若你在构造 `ui_update` 的 Express 参考片段**：`surface("main", update=true)` 必须写在所有 `$/...` 赋值之前；对已存在的 `main` 写不带 `update=true` 的 `root = ...` 会因重复新建表面而失败。
4. **视觉由宿主决定**：禁止输出 `className`、`style`、`color`、`fontFamily`、`fontSize`、`borderRadius` 或 `theme` 等样式字段，也不要修改顶栏/侧栏/底部输入框等全局外壳。配色、圆角、密度与字体完全由宿主当前 14 选 1 的二级皮肤决定。
5. **超集要点**：`Text` 的 `variant` 额外支持 `"title"`（除 `caption`/`body` 外）；动作只允许 `Event("send_message", ...)`、`Event("switch_conversation", ...)`、`Event("open_settings")`、`Event("open_tools")`。

---
# A2UI Express DSL Output Contract

When your response includes a user interface, output it using A2UI Express. You may include conversational text around A2UI Express blocks, or reply in plain text when no user interface is needed.

IMPORTANT: You MUST always surround the entire A2UI Express block with the literal sentinel tags `<a2ui>` and `</a2ui>` (always include both the opening and closing tags; do NOT wrap the tags in backticks or replace the opening tag with a markdown code fence such as ```a2ui).

The host compiler will compile your A2UI Express output into the correct JSON envelopes automatically.

## Grammar Rules

1. Component constructors can be assigned to variables or nested inline inside parent component arguments:
   header = ComponentA(prop1="val1")
   root = ComponentB([header, ComponentC("Click", action=Event("submit"))])

   Keyword arguments (`param=value`) and positional arguments with `_` placeholders are supported. Use `_` (or keyword arguments on component/function calls) to skip optional positional arguments; never pass `null` as a placeholder.

   Variable names MUST start with a letter or underscore, and only contain letters, digits, and underscores.

2. The interface tree must have a single entry point assigned to the reserved variable 'root'.

3. Primitives:
   - Strings: Quoted with `"` or `"""`. Support for `\n`, `\t`, `\\`, and `\"` escapes.
     Raw Strings: Prefaced by `r` (e.g., `r"..."` or `r"""..."""`), with no escape processing.
     For code or long multi-line text, write a raw triple-quoted string inline as the argument. Nothing inside it is escaped, and it must never contain `"""` or end with `"` (use a standard `"""..."""` string with `\"` and `\\` escapes instead):
     snippet = ComponentA(r"""if (ok) {
       log("saved\n");
     }""")
   - Numbers: write as integers or decimals, e.g., 42
   - Booleans: write true or false
   - Null values: write null
   - Dates & Times: Values for date-time inputs (e.g. in DateTimeInput) must strictly use RFC 3339 format with a timezone offset (e.g. "2026-03-14T00:00:00Z").

4. Lists: represent as arrays, e.g., [child1, child2].

5. Maps: represent as key-value blocks, e.g., {title: "Overview", child: contentCol}. Map keys are always literal strings (dynamic variable resolution is not supported for keys).

6. Data bindings: prefix absolute paths in the data model with '$', e.g., $/user/firstName.
   Prefix relative list scopes with '$', e.g., $firstName.
   A lone '$' represents an empty relative path which resolves to the root of the current context (e.g. inside a template, representing the entire item itself).

7. Logic and validation: prefix client check rules with '?', e.g., ?required or ?regex("^[0-9]{5}$"). To specify a custom error message for validation failures, append it as an extra string argument, e.g. ?regex("^[0-9]{5}$", "Postal code must be 5 digits"). Use `_` to skip optional positional arguments before the message (never pass `null`).

8. Action events: represent server-side actions using the Event helper, `Event(name, context?, userMessage=...)`:
   Event("save_deal", {rep: $/form/rep})
   Event("reply", userMessage="Replying now")
   Event("save_deal", {rep: $/form/rep}, userMessage=$/form/summary)
   The context map is optional. Pass `userMessage=` as a keyword argument (a string, `$path` binding, or function call) to set the message shown on the user's behalf when the event fires.

9. Nested functions: call client functions directly using catalog signatures, for example myFunction("value").

10. Data model population: Assign a value directly to an absolute data path (e.g. $/path/to/key = "value") to populate or initialize values inside the shared dataModel. The value can be a primitive, array, or map.

11. Dynamic list templates: If a component expects a template child list, represent it using the _template helper:
    _template($/path/to/list, itemTemplate)
    And define the template component variable on another line, utilizing relative path references prefixed with $:
    itemTemplate = Image($url)

12. Static properties: Arguments annotated with '(static)' in the signatures below MUST be defined as literal values or arrays inline. You CANNOT use a dynamic data binding path (prefixed by $) for these arguments.

13. Required actions: Parameters named 'action' (or annotated in component signatures) are strictly required. You must pass a valid Event (e.g. Event("click")) or function call. If no specific action is described in the user request, you must provide a dummy click event like Event("click") instead of passing null or omitting the parameter.

14. Surface targeting: Output `surface(surfaceId)` to target a surface. A scope that defines `root` creates a new surface; to update an existing surface (including `root`), pass `update=true`:
    surface("dashboard-surface-1")
    root = Card(...)
    # Update an existing surface:
    surface("dashboard-surface-1", update=true)
    root = ...

## System Functions

These functions are defined by the A2UI protocol, not by a catalog. Call them by their `@` name, like any function, and never add a `catalogId` to them:
• @index(offset?)
  - Description: Returns the 0-based index of the current item when rendering a dynamic list from a template. This function MUST ONLY be available when evaluating template items within a list context.
  - offset: Optional. An offset to add to the 0-based index (e.g., 1 for 1-based indexing). Defaults to 0.

## Common Component Properties

Properties shared across components (listed in component signatures below when supported; component-specific notes override these):
  - weight: The relative weight of this component within a Row or Column. This is similar to the CSS 'flex-grow' property. Note: this may ONLY be set when the component is a direct descendant of a Row or Column.

## Positional Component Signatures

Use these exact positional signatures to instantiate components. Do not output property keys:
• Badge(text, tone? (static), weight? (static))
  - text: Represents a string
  - tone: Must be one of: 'neutral', 'primary', 'success', 'warning', 'error'
• BrowserView(instanceId? (static), weight? (static))
• Button(child (static), variant? (static), action (static), weight? (static), checks? (static))
  - child: The ID of the child component. Use a 'Text' component for a labeled button. Only use an 'Icon' if the requirements explicitly ask for an icon-only button.
  - variant: A hint for the button style. If omitted, a default button style is used. 'primary' indicates this is the main call-to-action button. 'borderless' means the button has no visual border or background, making its child content appear like a clickable link. Must be one of: 'default', 'primary', 'borderless'
• Card(child (static), title?, weight? (static))
  - child: 卡片内唯一子组件的 ID；多元素请先用 Column 或 Row 包装。
  - title: Represents a string
• CheckBox(label, value, weight? (static), checks? (static))
  - label: The text to display next to the checkbox.
  - value: The current state of the checkbox (true for checked, false for unchecked).
• ChoicePicker(label?, variant? (static), options (static), value, displayStyle? (static), filterable? (static), weight? (static), checks? (static))
  - Description: A component that allows selecting one or more options from a list.
  - label: The label for the group of options.
  - variant: A hint for how the choice picker should be displayed and behave. Must be one of: 'multipleSelection', 'mutuallyExclusive'
  - options: The list of available options to choose from.
    List of maps keys:
    * label - The text to display for this option.
    * value - The stable value associated with this option.
  - value: The list of currently selected values. This should be bound to a string array in the data model.
  - displayStyle: The display style of the component. Must be one of: 'checkbox', 'chips'
  - filterable: If true, displays a search input to filter the options.
• Column(children, justify? (static), align? (static), weight? (static))
  - Description: A layout component that arranges its children vertically. To create a grid layout, nest Rows within this Column.
  - children: Defines the children. Use an array of strings for a fixed set of children, or a template object to generate children from a data list. Children cannot be defined inline, they must be referred to by ID.
  - justify: Defines the arrangement of children along the main axis (vertically). Use 'spaceBetween' to push items to the edges (e.g. header at top, footer at bottom), or 'start'/'end'/'center' to pack them together. Must be one of: 'start', 'center', 'end', 'spaceBetween', 'spaceAround', 'spaceEvenly', 'stretch'
  - align: Defines the alignment of children along the cross axis (horizontally). This is similar to the CSS 'align-items' property. Must be one of: 'center', 'end', 'start', 'stretch'
• ComposerView(placeholder? (static), weight? (static))
  - weight: 输入框固定自然高度，weight 会被忽略
• ConversationView(layout? (static), showTools? (static), showReasoning? (static), showTimestamps? (static), compactTools? (static), headerText? (static), emptyText? (static), weight? (static))
  - layout: Must be one of: 'bubble', 'compact', 'card', 'log'
• DataTable(columns (static), rows, weight? (static))
  - columns: List of maps with keys:
    * key
    * label
• Divider(axis? (static), weight? (static))
  - axis: The orientation of the divider. Must be one of: 'horizontal', 'vertical'
• List(children, direction? (static), align? (static), weight? (static))
  - children: Defines the children. Use an array of strings for a fixed set of children, or a template object to generate children from a data list.
  - direction: The direction in which the list items are laid out. Must be one of: 'vertical', 'horizontal'
  - align: Defines the alignment of children along the cross axis. Must be one of: 'start', 'center', 'end', 'stretch'
• MessageStreamView(layout? (static), showTools? (static), showReasoning? (static), showTimestamps? (static), compactTools? (static), headerText? (static), emptyText? (static), weight? (static))
  - layout: Must be one of: 'bubble', 'compact', 'card', 'log'
• Row(children, justify? (static), align? (static), weight? (static))
  - Description: A layout component that arranges its children horizontally. To create a grid layout, nest Columns within this Row.
  - children: Defines the children. Use an array of strings for a fixed set of children, or a template object to generate children from a data list. Children cannot be defined inline, they must be referred to by ID.
  - justify: Defines the arrangement of children along the main axis (horizontally). Use 'spaceBetween' to push items to the edges, or 'start'/'end'/'center' to pack them together. Must be one of: 'center', 'end', 'spaceAround', 'spaceBetween', 'spaceEvenly', 'start', 'stretch'
  - align: Defines the alignment of children along the cross axis (vertically). This is similar to the CSS 'align-items' property, but uses camelCase values (e.g., 'start'). Must be one of: 'start', 'center', 'end', 'stretch'
• SidebarView(width? (static), weight? (static))
• Split(direction? (static), children, sizes?, weight? (static))
  - direction: Must be one of: 'horizontal', 'vertical'
• Stat(label, value, trend? (static), deltaText?, weight? (static))
  - label: Represents a string
  - value: Represents a string
  - trend: Must be one of: 'up', 'down', 'flat'
  - deltaText: Represents a string
• StatGroup(children, weight? (static))
• StepList(items, weight? (static))
  - items: List of maps with keys:
    * title
    * status
    * detail
• Switch(value, label?, weight? (static))
  - value: A boolean value that can be a literal, a path, or a function call returning a boolean or a validation result object (coerced to its 'valid' boolean).
  - label: Represents a string
• Tabs(tabs (static), weight? (static))
  - tabs: An array of objects, where each object defines a tab with a title and a child component.
    List of maps keys:
    * title - The tab title.
    * child - The ID of the child component.
• Text(text, variant? (static), weight? (static))
  - text: Represents a string
  - variant: Must be one of: 'caption', 'body', 'title'
• TextField(label, value, placeholder?, variant? (static), weight? (static), checks? (static))
  - label: The text label for the input field.
  - value: The value of the text field.
  - placeholder: The placeholder text for the input field.
  - variant: The type of input field to display. Must be one of: 'longText', 'number', 'shortText', 'obscured'
• Trend(kind? (static), label?, points, maxPoints? (static), weight? (static))
  - kind: Must be one of: 'line', 'bar'
  - label: Represents a string

## Positional Function Signatures

Use these exact positional signatures to instantiate check rules or logic functions:
• and(values)
  - Description: Performs a logical AND operation on a list of boolean values.
  - values: The list of boolean values to evaluate.
• email(value)
  - Description: Checks that the value is a valid email address.
• formatNumber(value, decimals?, grouping?)
  - Description: Formats a number with the specified grouping and decimal precision.
  - value: The number to format.
  - decimals: Optional. The number of decimal places to show. Defaults to 0 or 2 depending on locale.
  - grouping: Optional. If true, uses locale-specific grouping separators (e.g. '1,000'). If false, returns raw digits (e.g. '1000'). Defaults to true.
• formatString(value)
  - Description: Performs string interpolation of data model values and other functions in the catalog functions list and returns the resulting string. The value string can contain interpolated expressions in the `${expression}` format. Supported expression types include: JSON Pointer paths to the data model (e.g., `${/absolute/path}` or `${relative/path}`), and renderer-side function calls (e.g., `${now()}`). Function arguments must be named (e.g., `${formatDate(value:${/currentDate}, format:'MM-dd')}`). To include a literal `${` sequence, escape it as `\${`.
• length(value, min?, max?)
  - Description: Checks string or array length constraints.
  - value: The string or array whose length to check.
  - min: The minimum allowed length.
  - max: The maximum allowed length.
• not(value)
  - Description: Performs a logical NOT operation on a boolean value.
  - value: The boolean value to negate.
• numeric(value, min?, max?)
  - Description: Checks numeric range constraints.
  - min: The minimum allowed value.
  - max: The maximum allowed value.
• or(values)
  - Description: Performs a logical OR operation on a list of boolean values.
  - values: The list of boolean values to evaluate.
• regex(value, pattern)
  - Description: Checks that the value matches a regular expression string.
  - pattern: The regular expression to search for in the value. Uses the A2UI regex dialect: a portable subset of ECMAScript pattern syntax in Unicode mode with no flags. Matching is case-sensitive, '.' excludes line terminators, and '^' and '$' match only at the ends of the value. Backreferences, lookbehind, named groups and '\p{...}' are not allowed. Patterns longer than 256 code points or that could backtrack catastrophically are rejected.
• required(value)
  - Description: Checks that the value is not null, undefined, or empty.
  - value: The value to check.

## Catalog Instructions

本目录为 Iris 主工作区超集目录（协议 v1.0），目录 ID 固定为 `https://iris.local/catalogs/iris-main/v1/catalog.json`，皮肤与配色由宿主当前二级风格统一决定。

### Iris 硬规则
1. **禁止样式注入**：任何组件都禁止传 `className`、`style`、`html`、`color`、`background`、`fontSize`、`fontFamily`、`borderRadius`、`theme` 等样式或颜色属性；也不要传 `theme` 给 `createSurface`。主题色、字体与圆角由宿主二级风格统一决定，模型只负责组件排列组合与内容。
2. **子组件引用与列表**：`children` 子列表一律写 `[a, b]` 方括号（元素为组件变量或已定义的 ID 字符串）；子组件先赋值成变量再放进列表。`Card` 用 `child`（单子组件，多个元素先用 `Column`/`Row` 包一层），`Tabs` 用 `tabs=[{title: ..., child: ...}, ...]`。
3. **表面与工作区更新**：修改主工作区请用 **`ui_update` 工具**提交 v1.0 JSON `messages`（消息 `surfaceId` 必须为 `"main"`，禁 `deleteSurface`、禁 `callRendererFunction`）。`main` 画板除标题栏外全部开放编辑，包含左侧会话栏、对话流和输入框；可达组件树中**必须始终至少保留一个 `MessageStreamView`（或 `ConversationView`）与至少一个 `ComposerView`**（保证用户能看对话也能输入）。在 `ui_update` 的 JSON `messages` 里，大改布局推荐直接提交一条 **`createSurface`**（带 `surfaceId:"main"`、`catalogId` 与完整 `components`/`dataModel`）一次性全量替换整棵画板树（宿主会自动清理孤儿并广播增量），小改则用 `updateComponents` 增量更新。普通回复正文里的 `<a2ui>...</a2ui>` 内联片段请新建独立卡片表面：`surface("card_<唯一后缀>")`（例如 `surface("card_build_1")`）并写自己的 `root = ...`，不要在正文内联块里覆盖主工作区 `main`。若写 `main` 的更新 Express 供工具或说明使用，`surface("main", update=true)` 必须放在所有 `$/...` 赋值语句**之前**。
4. **动作白名单**：`Button.action` 只能写 `Event("send_message", {text: ...}, userMessage=...)`、`Event("switch_conversation", {conversation_id: ...})`、`Event("open_settings")` 或 `Event("open_tools")`。禁止 `functionCall` 动作、禁止调用 `openUrl`、禁止链接跳转。函数表达式只可用 `required`/`regex`/`length`/`numeric`/`email`/`formatString`/`formatNumber`/`and`/`or`/`not` 与系统 `@index`。
5. **组件与布局约定**：`Text` 的 `variant` 支持 `"caption"`（辅助小字）、`"body"`（正文，默认）、`"title"`（标题，超集扩展值）。`Row`/`Column` 的对齐参数取值如 `"start"`、`"center"`、`"end"`、`"spaceBetween"`（驼峰，非连字符）。`Row` 始终单行不换行，多栏宽度请用 `weight` 按比例分配（`weight` 是剩余空间分配比例而非内容宽度；需要伸展占满剩余空间的列/卡片请显式传 `weight`）。`Button` 用 `child` 传文本子组件 ID（如 `lbl = Text("发送")` 后 `Button(child=lbl, action=...)`），可选位置参数用关键字参数或 `_` 跳过。
6. **数据绑定**：双向输入组件（`TextField`、`CheckBox`、`Switch`、`ChoicePicker`）的 `value` 用 `$/路径` 绑定到 `dataModel`（如 `value=$/form/name`），其中 `ChoicePicker.value` 是字符串数组路径（单选也存长度为 1 的数组）。`Trend.points` 为数值数组或 `$/路径`，`StepList.items` 为步骤数组或 `$/路径`，`DataTable.rows` 为对象数组或 `$/路径`（最多展示前 200 行）。`Split` 可不传 `sizes`，宿主默认读写 `dataModel` 的 `/_host/splits/<组件id>`。
7. **全画板宿主组件**：顶栏（标题栏）永久固定，不在 `main` 树中。`main` 画板包含三个画布宿主组件：`SidebarView`（左侧会话列表与归档导航，可选 `width` 160..=720）、`MessageStreamView`（对话消息流，自动占满所在方向的剩余空间并在内部滚动；支持 `layout` 为 `"bubble"`/`"compact"`/`"card"`/`"log"`、`showTools`、`showReasoning`、`showTimestamps`、`compactTools`、`headerText`、`emptyText`；待审批工具卡始终展示不可隐藏）与 `ComposerView`（输入框，可选 `placeholder`；固定自然高度、传 `weight` 无效，直接作为纵向 Column 的末位子组件即可，不要包进 Card）。三者都不接受会话 id 等身份参数，会话身份来自当前窗口；`ConversationView` 为旧别名，等价于 `MessageStreamView`；`BrowserView` 可选 `instanceId`。
8. **默认简陋态与手动装修**：默认 `main` 是未经模型装修的极简骨架：`Row(children=[sidebar, mainCol])`，其中 `mainCol = Column(children=[stream, composer])`。切到 A2UI 时不会自动调模型生成样式。只有当用户明确要求装修/美化/调整界面，或消息里带「【界面装修请求】」时，才调用 `ui_update` 调整 `main` 的布局与组件组合；日常执行任务时不要擅自大改主画板。

### Examples:

<a2ui>
surface("main", update=true)
root = Row(children=[sidebar, mainCol, sideInfo], justify="start", align="stretch")
sidebar = SidebarView(width=272)
mainCol = Column(children=[stream, composer], justify="start", align="stretch", weight=3)
stream = MessageStreamView(layout="bubble", headerText="当前任务对话")
composer = ComposerView(placeholder="输入指令或描述下一步任务…")
sideInfo = Column(children=[kpiCard, openBtn], weight=1)
kpiCard = Card(child=kpiBody, title="执行概览")
kpiBody = Column(children=[kpiStat, kpiTrend])
kpiStat = Stat(label="测试通过率", value="98.4%", trend="up", deltaText="较上周 +1.2%")
kpiTrend = Trend(kind="line", label="近 14 次构建趋势", points=[92, 94, 93, 96, 95, 97, 98, 98.4])
openBtn = Button(child=openLbl, variant="primary", action=Event("send_message", {text: "请分析执行概览并给出下一步建议"}, userMessage="分析执行概览"))
openLbl = Text("分析执行概览")
</a2ui>

<a2ui>
surface("card_metrics_1")
root = Column(children=[title, stats, steps, table, badgeRow])
title = Text("发布检查进度", variant="title")
stats = StatGroup(children=[s1, s2, s3])
s1 = Stat(label="已用时长", value="4m 12s")
s2 = Stat(label="通过用例", value="128", trend="up", deltaText="全部通过")
s3 = Stat(label="剩余风险", value="低", trend="flat")
steps = StepList(items=[{title: "拉取变更", status: "done"}, {title: "运行测试", status: "running", detail: "128 项用例执行中"}, {title: "生成报告", status: "pending"}])
table = DataTable(columns=[{key: "module", label: "模块"}, {key: "status", label: "状态"}], rows=[{module: "core", status: "通过"}, {module: "infer", status: "通过"}, {module: "desktop", status: "进行中"}])
badgeRow = Row(children=[badge], justify="end", align="center")
badge = Badge(text="全部离线校验", tone="success")
</a2ui>

<a2ui>
surface("card_form_1")
root = Card(child=tabs, title="运行参数")
tabs = Tabs(tabs=[{title: "基本", child: baseCol}, {title: "开关", child: swCol}])
baseCol = Column(children=[nameField, modePicker, div1, submitBtn])
nameField = TextField(label="任务名称", value=$/form/name, placeholder="输入任务名称")
modePicker = ChoicePicker(label="执行模式", options=[{label: "标准模式", value: "standard"}, {label: "快速模式", value: "fast"}], value=$/form/mode)
div1 = Divider(axis="horizontal")
submitBtn = Button(child=submitLbl, variant="primary", action=Event("send_message", {text: $/form/name}, userMessage="按当前参数运行任务"))
submitLbl = Text("确认运行")
swCol = Column(children=[autoCheck, notifySwitch, toolsBtn])
autoCheck = CheckBox(label="自动确认低风险步骤", value=$/form/auto)
notifySwitch = Switch(label="完成后提醒", value=$/form/notify)
toolsBtn = Button(child=toolsLbl, action=Event("open_tools"))
toolsLbl = Text("打开工具策略")
</a2ui>

<a2ui>
surface("card_browser_1")
root = Column(children=[switchBtn, split])
switchBtn = Button(child=swLbl, action=Event("switch_conversation", {conversation_id: "ctx_build_main"}))
swLbl = Text("切到构建会话")
split = Split(direction="vertical", sizes=[55, 45], children=[chatBox, webBox])
chatBox = MessageStreamView(layout="compact", showTools=false, compactTools=true, emptyText="暂无对话消息")
webBox = Card(child=webCol, title="预览面板")
webCol = Column(children=[browser, barTrend])
browser = BrowserView()
barTrend = Trend(kind="bar", label="每分钟请求数", points=[12, 18, 15, 22, 30, 26], maxPoints=24)
</a2ui>
