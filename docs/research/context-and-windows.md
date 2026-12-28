# 会话多窗口与主动上下文治理（ACP）调研

日期：2026-12-25。基线：`master 3471528`。

需求来源（Ruofeng 口述整理，「绘画」按同音还原为「会话」）：

1. **会话多窗口**：一条会话可以独立出来成为桌面窗口。
2. **侧边栏定位重大改变**：原来侧边栏是「标签页索引」，用户按会话分割上下文、把不同工作分给不同会话；接下来希望用「类似 billion-context 的这个 skill」做**一个主会话**，由这一个会话把所有任务区分干净。
3. **什么时候用多窗口**：主会话里派生的子代理，或者确实需要区分两个会话、两个上下文的场景，用会话多窗口打开并排看。

本文只做调研与方案论证，对应终态契约为 [`docs/prd/session-workspace.md`](../prd/session-workspace.md)。文中「实测」均指本机（Node v24.18.0）对 npm 包真实执行的验证；「上游自陈」指上游论文/README 的数据，未独立复现。

> **决策记录更新（2026-12-25，Ruofeng 拍板，覆盖下文方案推荐冲突处）**：
> 1. **上下文折叠用纯 Rust 在底层自研**：受 billion-context 启发，在 `crates/core` 实现折叠内核（`core::compact`），**取代已有 compact/归档机制**，做成底层默认能力，**每一个会话都默认带折叠**。不采用下文推荐过的内嵌 `rquickjs` 跑 `acp-kernel`（P-A）、Node sidecar（P-B）或 HTTP 代理路线——下文保留这些内容仅作机制原理、参数坑与备选评估的历史依据。
> 2. **Rust 自研的「不造轮子」评估记录**：已评估官方 npm `acp-kernel`（纯 TS，需 JS 引擎或 Node 子进程且标签污染工具参数）、官方 HTTP 代理（代理另存账本破坏 `Context` 唯一来源）、第三方 Rust 移植 crate `billion-context` 0.7.0（非官方维护、关键节点空实现、工具改名与提示词裁剪、中文 token 估算偏差 +46.6%）与 `hanafubuki-agent-compression`（绑定其他项目内部 crate）。由负责人明确指定纯 Rust 自研后，在 PRD 附录与本记录中完整留档，实施提交信息须同步写明。
> 3. **`delegate` 出来的内容一键新窗口打开**：主会话流里的每张 `delegate` 工具卡固定带「新窗口打开」按钮（卡片刚发起即可点，后端等子记录就绪自动开窗），打开的子代理窗口同时展示子代理执行流与本次委派指令/返回结果全文。
> 4. **其余产品默认值按推荐定稿**：固定 `local:iris` 常驻主工作台；内嵌浏览器面板只放主窗口。
> 5. **新窗口与主会话一样自由对话**：从 `delegate` 卡「新窗口打开」得到的窗口是一条完整的一等会话，与主会话使用相同的对话组件与交互（连续多轮自由聊天、流式、停止、审批、折叠、历史持久化），不加只读围观或受限插话限制、不加常驻提示条。
> 6. **不改底层数据架构、会话归 `infer` 管、UI 由底层数据结构驱动（最新架构拍板，覆盖此前上层建模方案）**：
>    - 会话还是同一个会话概念，主会话和子代理会话都归 `infer` 管；不在宿主 `ConversationRecord` 加 `origin="subagent"` 或任何子代理字段、不为子会话建 `conversations/<...id>.json` 副本、不镜像子会话消息流。
>    - 「新窗口打开」用统一会话指针 `(agent_ref, context_id)`，既能开主会话也能开子会话，同一接口同一窗口组件。`delegate` 卡上的「新窗口打开」按钮在卡片刚发起时即可点（前端等 `delegate` 结果返回 `context_id` 后自动调通用开窗接口），无需专用开窗后端路由。
>    - 会话完整历史直接读 `infer` 的 `SessionStore`（`Context`）只读投影；实时进展用 `infer` 已有的官方 A2A `ListTasks` / `SubscribeToTask` 与取消 `CancelTask` 驱动，宿主只维护不落盘的按 `context_id` 内存广播频道。`delegate.rs` 逻辑不改、不加 Observer trait。
>    - 折叠块账本**不新建数据库表、不持久化 `CompactState`**，直接从 `Context` 中已落盘的 `compress` 工具调用与结果 JSON 确定性重放派生。子会话窗口的自由对话直接以子 `context_id` 向 `infer` 对应卡发 A2A 消息续写同一底层上下文。

---

## 一、结论先行

1. **`billion-context` 不是一份 Markdown skill，而是一套「模型写摘要、内核管账本」的主动上下文引擎（ACP, Active Context Pruning）**。
   - 它给模型 `compress` 等工具，摘要由模型自己在工具参数里写，内核**从不调用模型**；宿主每轮调模型前用 `processTurn` 把完整历史投影成「折叠后的视图」。
   - 官方可嵌入的纯内核是 npm `acp-kernel`（纯 TypeScript ESM、运行时零 npm 依赖、同步纯函数）。`billion-context` 主仓是把它包成 HTTP 代理与各宿主插件的发行版。
   - 项目里的 `skill` 模块是**渐进披露**机制（模型主动调 `skills_list` → `skill_load` 才读正文，宿主和 `infer` 都不会自动把 SKILL.md 塞进 `system_prompt`）。所以单靠往 `skills/` 放一份 SKILL.md **做不到**上下文压缩；真正的能力必须落在 `infer` 原生工具 + 推理请求前的视图投影上，提示词规则复用上游导出文本注入 system prompt。
2. **推荐路线（注：本点原推荐内嵌 `acp-kernel` 已被上方「决策记录更新」覆盖，定稿改为纯 Rust 在 `core` 自研底层折叠）**：不挂外部 HTTP 代理；在 Rust 底层实现模型写摘要、按原子回合粒度折叠视图、块账本随 `SessionStore` 同库持久化的折叠内核，配 4 个原生 `DynamicTool`（`compress` / `decompress` / `search_context` / `context_status`）在每次推理请求前生成折叠视图，原始 `Context` 在 `infer.db` 中一字不删。具体终态契约见 `docs/prd/session-workspace.md` 第四节。
3. **「一个会话区分所有任务」靠两件套配合，而不是只靠压缩**：
   - **串行完成的任务段**：主会话内用 ACP 折叠成带 `topic` 的摘要块（T1，积压或跨阶段再升 T2/T3），模型只看摘要看全貌，需要细节再 `decompress` / `search_context`。
   - **需要独立上下文或高噪音试错的任务**：走已有的 `delegate` 子代理（独立 `context_id`、独立上下文和独立 ACP 账本），只把结论带回主会话。
   - 上游论文的对照实验还表明：收益大头来自「哲学提示词 + `<acp>` 消息标签」引导模型减少盲目重读，而不只是压缩动作本身。因此工具 schema 和提示词规则应尽量原样用上游，不要自己改写一份简化版。
4. **「会话多窗口」底座比预想的好，但有 4 个真实代码缺口必须先补**：
   - 好消息：宿主 `ConversationStore` 已经是「每会话一份 `ConversationRuntime` + `broadcast` 事件 + 独立 `context_id` + 独立 `scope_token` + 独立取消令牌」；回合用 `tokio::spawn` 跑，断开 SSE 不取消（`api.rs:297`、`turn.rs:4`）。
   - 缺口 1（窗口生命周期与权限）：Tauri 只有一个硬编码 `"main"` 窗口，capabilities 只放行 `"main"`；`main.rs:150-154` 在 `ExitRequested` 时**无条件**停宿主，多窗口下可能关一个窗口就把全部推理停掉。
   - 缺口 2（全局 `active_id` 串台）：`POST /api/chat`、`/api/chat/cancel` 和旧 `/api/session/reset` 在缺省参数时回退到全局 `active_id()`（`api.rs:262`、`:350`、`:388`），前端 `App.tsx:601` 仍在调 `resetSession()`。两个窗口并发操作时存在清错/取消错会话的风险。
   - 缺口 3（围观事件流）：前端只在发起 `POST /api/chat` 的那条 SSE 响应上收事件。窗口 B 发起或 `delegate` 触发的回合，开着同一会话的窗口 A 收不到实时流。
   - 缺口 4（子代理没有独立界面消息流）：子代理目前只是主会话里的一张 `delegate` 工具卡。它的 `context_id` 与上下文在 `infer.db` 里真实存在，但宿主侧没有对应的一等 `ConversationRecord` 消息流（详见第五节）。要「把子代理弹出窗口看和管」，这是必须补齐的核心工作。

---

## 二、`billion-context` / `acp-kernel` 机制调研

### 2.1 项目家族与许可证

| 项目 / 包 | 角色 | 版本（2026-12-25 核查） | 许可证 |
| --- | --- | --- | --- |
| `ranxianglei/billion-context`（npm `billion-context`） | HTTP 代理（默认 `127.0.0.1:8787`）+ 各宿主插件（Pi/OpenCode/Claude/Codex 等） | npm `0.1.219`，内置 vendored `kernel/` 为 `0.0.243` | 主仓 GitHub API 标 `Other` |
| `ranxianglei/acp-kernel`（npm `acp-kernel`） | 框架无关纯内核：压缩流水线、块账本、ref 映射、解压/检索/status、工具 schema 与提示词 | npm 公开正式版 `0.0.101`（落后于代理内 vendored `0.0.243`） | **MIT + 附加署名义务** |
| `acp-kernel/wire` | 协议编解码（OpenAI Chat / Responses / Anthropic / Google）与 `deriveMessageId` | 随 `acp-kernel` 同包 | 同上 |

- **附加署名义务**：在「用户可见地使用它的产品/服务」中须声明使用了 `acp-kernel` 并附仓库链接（https://github.com/ranxianglei/acp-kernel ）。落进产品后应在「设置 / 关于」界面放固定声明，不只是写在 Rust 注释里。
- **版本取舍**：`billion-context` 主仓里 vendored 的内核更新（`0.0.243` 把 `compress` 参数收窄成单一字符串格式，并新增块生命周期工具、`decompress toFile` 自动落盘等），但**没有作为独立 npm 包发布**。遵循「不复制粘贴上游代码、直接调官方发布物」，应依赖 npm 正式包 `acp-kernel`（锁定 `0.0.101`），不去引用 `billion-context` 包内的私有 vendored 路径。
- **CCR（`acp_retrieve`）在上游的演进**：公开 `acp-kernel@0.0.101` 里 CCR 是可选开关（默认关）；`billion-context` 主仓后来在 `#9228` 已**移除 CCR**。CCR 关闭时不需要维护第二份原文 `contentStore`，和 Iris「原始 `Context` 唯一来源」最契合（见 4.4）。

### 2.2 心智模型与每轮流水线

核心模型（`acp-kernel` `README.md` / `DESIGN.md`）：

```text
processTurn({ messages, state, config, tokenCount, renderTags? })
  -> { messages: 当轮投影视图, state: 新状态, nudge?, contentStore? }

applyCompression({ ranges: [{ startRef, endRef, summary, topic? }], messages, state, config })
  -> { state: 新状态, result: { blocksCreated, tokensCompressed, errors, warnings } }
```

- **内核无状态、零 I/O**：`state` 是普通 JSON 对象，每次传入传出，由宿主决定怎么存。`createCore()` 返回 `processTurn`、`applyCompression`、`retrieve`、`decompress`、`search`、`status` 六个方法（实测）。
- **`processTurn` 默认流水线顺序**（官方 `README.md` 与 `DESIGN.md`）：
  `assign-refs` → `sync-blocks`（含 young→old 晋升、active 同步）→ `merge-blocks`（老代块合并，支撑 T1→T2→T3 分层摘要，不做按年龄 GC）→ `prune`（删掉被覆盖消息、插入摘要块）→ `ccr-store`（仅 `ccr.enabled`）→ `absorb-hide` / `crush` / `absorb-prompt`（默认关）→ `filter`（保护区过滤）→ `hide-compress-calls` → `recommend` → `nudge-inject` → `emergency-truncate`（最后兜底，只截断超大工具输出）→ `render-refs`。
- **分层块结构**（实测与 `types.d.ts`）：`{ blockId: "b1", runId, tier: 1|2|3, topic?, summary, directMessageIds, effectiveMessageIds, directBlockIds, compressedTokens, createdAt, survivedCount, generation: "young"|"old", active }`。`directMessageIds` 是原始消息，`directBlockIds` 是被上层块吸收的下一层块 id，支持逐层展开。
- **默认配置关键数值**（实测 `defaultConfig(128000)` 与 `defaultConfig(64000)`）：

| 字段 | 默认值 | 对 Iris 的影响 |
| --- | --- | --- |
| `modelContextLimit` | 由调用方传 | `Provider` 目前**没有**上下文窗口字段，需新增（默认建议 128000，可配置） |
| `nudge.minContextLimitPct` / `maxContextLimitPct` | `0.45` / `0.75` | 达到窗口 45% 起开始增长门控 nudge |
| `nudge.emergencyThresholdPct` | `0.95` | 紧急阈值 |
| `nudge.growthFloor` / `minGrowthFloor` | `50000` / `20000` | **不随 `modelContextLimit` 缩放**！64K 窗口下增长 5 万 token 才再 nudge 太迟钝，必须按窗口显式调小 |
| `compress.minCompressRange` | `5000`（字符） | 实测小于该长度拒绝压缩并返回错误说明；想做「做完一个中等任务就压」需调小 |
| `compress.minSummaryLength` / `maxSummaryLength` | `50` / `20000`（字符） | 摘要太短会拒绝（防空摘要），由上游校验 |
| `preserveRecentMessages` / `preserveRecentTokens` | `5` / `5000` | 尾部保留最近 N 条及最近若干 token；另有 `0.0.243` 已调为 3 |
| 最近用户消息保护 | 开启（`preserveRecentMessages > 0` 时） | **最后一条 `user` 消息本身**受保护；实测若尾部 `preserveRecentTokens` 把整段覆盖，整段都不可压 |
| `protectedTools` / `protectedLatestTools` | `[]` / `[]` | 可按工具名保护（`compress`、`acp_rule` 恒硬保护）；`protectedLatestTools` 适合保护最新快照类工具 |
| `ccr.enabled` / `absorb.enabled` / `crush.enabled` / `imageCompression.enabled` | 全为 `false` | 默认关闭，保持精简 |

### 2.3 内核已经保证的「线协议安全」与缓存不变量（自研最容易踩的坑）

这部分是「不造轮子」最硬的依据。压缩区间边界不是随便按下标切，上游内核已经处理：

1. **工具调用与结果原子配对（INV2）**：`computeIntegrityWithdrawals`（`dist/turn-integrity.d.ts`）保证被折叠区间不能把 assistant 的 `tool_calls` 和对应 `tool` 结果拆散；跨保护区边界的配对会把整对「撤回保留在可见区」（实测返回 `warnings`：`Withdrawn 1 message(s) ... to keep 1 tool call/result pair(s) intact`），避免 OpenAI 兼容网关 HTTP 400。
2. **思考块与回复配对（INV1）**：`computeTurnGroups` 把「reasoning 段 + 紧随的 assistant 文本/工具调用 + 配对 tool results」视为原子回合。DeepSeek 等严格思考回放模型要求 `reasoning_content` 与回复一起回传（`reasoning-pairs.d.ts` 注释引用 DeepSeek 报错 `reasoning_content in the thinking mode ...`），内核折叠时保证不丢一半。
3. **首条用户消息钉住（First-user pin）**：`prune` 先查 pin 再查 covered，首条 user 消息即使被覆盖也原文保留，保证严格 provider「至少一条 user 消息」的要求（`DESIGN.md §8.1`）。
4. **摘要插入点配对安全**：摘要消息插在被覆盖最早消息的位置，但经 `pairSafeAnchorIndex` 校正，不会插进 `tool_calls` 与它的 `tool_result` 之间。
5. **媒体内容不盲目折叠**：带图片等附件的消息默认从压缩区间排除并给 `warnings`（实测代码含 `Excluded ... message(s) carrying image/attachment payload(s)` 警告逻辑，注释引用 `#188`），防止图片字节折叠后无法恢复。
6. **token 标签字节冻结（实测）**：`state.tokenSnapshot`（运行时字段，`.d.ts` 未全部列出）按 ref 记录首次渲染的 token 数。实测同一消息在 `tokenCount` 从 100 改为 99999 后两次 `processTurn` 输出标签均为 `<acp tokens="3" type="text">m00001</acp>`，字节完全一致，不破坏前缀缓存。
7. **摘要消息角色与前缀锚点（上游经验）**：内核 `prune` 生成的摘要载体是 `id: "acp_summary_bN"`、`role: "system"`、文本 `"[Compressed conversation section] — <topic>\n<summary>"`（实测）。但 `billion-context` 代理层专门用 `systemToUser`（`src/util.ts:652`）把它改写成 **`user` 角色**留在原位——原因是 SGLang 等严格后端只允许 index-0 一条 system，且保留头部 system 不变才能保住前缀缓存锚点。同时上游约定：静态压缩规则进 system prompt（字节不动），**nudge 作为每轮临时尾部 user 消息注入、压完即消失、绝不写回历史**。

### 2.4 工具面与提示词资产（全部可直接导入）

- `ACP_TOOL_NAMES`（0.0.101 实测）：`compress`、`decompress`、`search_context`、`acp_status`、`acp_cache`。
  - `ACP_TOOLS_OPENAI` / `COMPRESS_TOOL_OPENAI` 等：现成 OpenAI 扁平形态 `{type: "function", function: {name, description, parameters}}`。
  - `compress` schema 的顶层字段为 `topic / content / startId / endId / startRef / endRef / summary`。**硬约束**：顶层必须保持 plain object，不能有顶层 `oneOf`/`anyOf`/`required`（否则 Anthropic 或严格网关 400），宽容解析交给上游 `parseCompressInput` / `applyCompression` 内部，不要在宿主侧预收窄。
  - `decompress` OpenAI 参数：`{blockId, toFile?, full?}`；`search_context`：`{query, limit?}`；`acp_status`：`{}`。
  - `acp_rule` 在 0.0.101 有运行时状态与 `addRule` / `listRules` / `removeRule` 函数，但没有像其他 5 个那样的现成 `*_TOOL_OPENAI` schema 导出，故默认先用现成 5 工具，不为了自写 schema 增加面。
- **解压的两种语义**（上游 `billion-context/src/decompress-shared.ts` 与 `acp-kernel/src/decompress`）：
  - **cache-safe 读（默认推荐）**：`collectBlockContent(state, block, messages, { full })` → `{ text, count }`，**不改 `state`**，摘要在原位不动，原文作为本次工具结果返回。前缀缓存完全不受影响（`full=false` 返回下一层摘要与直属原文，嵌套块保持摘要；`full=true` 到原始消息）。
    - 注意参数顺序实测为 `(state, block对象, messages, options)`，传错顺序会抛 `block.directBlockIds is not iterable` TypeError——必须在薄桥里按上游 `.d.ts` 签名调用并用测试锁住。
    - 上游 `toFile`（把正文写文件只回路径）属于宿主侧 I/O。为防模型写任意路径，Iris 适配层不支持任意路径 `toFile`，默认直接返回正文，并用上游 `applyAcpToolOverrides` 在描述里说明。
  - **真解压（原地展开）**：`deactivateBlock` / `markBlockRestoredInline` 会把消息重新放回可见视图（改变折叠状态与前缀缓存），默认不作为默认行为。
- **检索正确入口**：`core.search` 只按简单条件过滤块；完整检索用上游导出的 `searchBlocks(docs, query, options)` 配合 `blockDocs(state)` 与 `messageDocs(inputs)`（`src/search/index.ts` 注释明确 `docs` 由 `blockDocs() + messageDocs()` 组成，`messageDocs` 注释说明从宿主 append-only 会话日志构造被折叠原文的检索文档并关联归属 `blockId`）。
- **提示词原文（不要自己改写）**：上游导出 `COMPRESS_PHILOSOPHY`、`HOW_TO_COMPRESS_RULES`、`TIER2_DISTILL_RULES`、`TIER3_CONDENSE_RULES`、`defaultPrompts()`、`buildCompressSystemPrompt(...)`、`RULES_USAGE_PROMPT`、`applyAcpToolOverrides` 等。`HOW_TO_COMPRESS_RULES` 已写清 KEEP（带行号完整路径、函数签名、精确错误串、决策与理由、精确数值、目标演化、用户原话引用带 ref）与 DROP（冗长日志、重复读取、死胡同只留一行教训）及优先级。
- **覆盖四段承重规则的保护**：上游注释说明覆盖 `COMPRESS_PHILOSOPHY` 等核心段落需要 `acknowledgeRisk: true`，我们**不覆盖它们**，只在末尾追加一小段中文的 Iris 编排约定。

### 2.5 实测复现记录（npm `acp-kernel@0.0.101`，Node v24.18.0）

用 `npm pack acp-kernel` 取包后直接以 ESM 导入 `dist/index.js` 与 `dist/wire/index.js` 运行：

1. **`renderTags: "all"`（默认）会污染工具参数 JSON**：实测 assistant 的 `tool_calls.function.arguments` 被渲染成 `"<acp tokens=\"3\" type=\"shell\">m00003</acp>\n{\"cmd\":\"ls\"}"`——不再是合法 JSON，回传给模型网关可能导致校验失败或让模型模仿错误参数格式。改用 **`renderTags: "text-only"`** 后，同条 `tool-call` 的 `text` 实测保持 `{"cmd":"cargo check"}` 原样，而 user/assistant 文本仍带 `m0000N` ref 标签。因此 **`renderTags` 必须固定 `"text-only"`**。
2. **`openaiToCore` 的 id 是内容哈希 + 重复簇序号**：相同内容第 2 次出现得到 `h_xxx_1`（`deriveMessageId` 注释与实测一致）。它的设计目标是「删除中段时其它 id 不漂移」；而 Iris 的 canonical `Context` 在 `infer.db` 中是**只追加、不重排、不删中段**的，因此 Rust 适配层可以直接用确定性位置 id（如 `u{消息下标}`，拆片加后缀）作为原始 id，既稳定可读，又能把存活分片无损映射回原 `rig::Message`。
3. **保护区和最小长度/摘要长度的真实报错**：区间落在 `preserveRecentTokens` / 最近 user 保护区时返回 `Range is entirely within the protected zone ...`；区间太小时返回 `Total compressible content too small (... min 5000 ...)`；摘要正文小于 `minSummaryLength`（默认 50 字符）时返回 `Summary too short (13 chars, min 50). The summary must capture the compressed range's key information.`（实测）。这些都是**工具结果内的结构化错误返回**（`result.errors`），不是异常崩溃，模型看到后可以调整区间或加长摘要重试——与 `Inference` 现有「工具失败回填而不中断」完全兼容。
4. **检索入口实测**：`core.search(query, state)` 的覆盖面有限（实测对已命中块的英文关键词返回空数组）；上游面向模型 `search_context` 工具的公开检索入口是 `searchBlocks(docs, query, options)`，其中 `docs = [...blockDocs(state), ...messageDocs(messageInputs)]`。`messageInputs` 项为 `{ ref, role, text, blockId?, tier? }`（`ref` 用 `state.messageRefs.byRaw` 查得的 `m0000N` ref）。实测 `searchBlocks([...blockDocs(st), ...messageDocs(inputs)], "XYZZY42", { limit: 5 })` 能返回带 `preview`、`score`、`ref`、`role` 的正确命中列表，默认算法为上游 `hybrid`。
5. **一次成功折叠后的可见视图**（`renderTags: "text-only"`）：被覆盖且未撤回的消息从列表消失，摘要出现在原位置（内核 role 为 `system`、id `acp_summary_b1`，Iris 适配层映射为 `user`），首条 user 消息原文钉住保留；`collectBlockContent(state, block, msgs, { full })` 可基于 `state` + 原消息列表工作。

### 2.6 上游论文与生产教训（上游自陈，未独立复现）

来源：`billion-context/paper/` 论文（Model-Driven Incremental Hierarchical Compression v0.2，有中文译本）与仓库 issue/报告。

- **规模数据（上游自陈）**：4.5 个月、3 个宿主、174,327 次模型调用、累计 187.6 亿输入 token（跨宿主约 247 亿）、204,800 窗口零溢出、马拉松会话 8,584–12,049 次调用；活跃间隔下缓存读占比 94.2%。
- **模型自己写摘要 + 无额外 LLM 调用**：默认路径不产生额外模型调用（代理的 `externalSummary` 和 `preflight` 超窗兜底是可选/例外路径，preflight 会暗中额外调模型，属于宿主需警惕的计费点）。nudge 故意**不告诉模型当前填充百分比**（防模型锚定「20% 很健康」），只给指令与可压缩区间尺寸列表。
- **留存率与对照实验**：阈值触发一次性大压缩留存率随代次按 `ρ^k→0` 衰减；增量分层折叠单次留存约 `1/8`（工具主导约 `1/24`）且不复合衰减。反直觉对照：**只保留哲学提示 + `<acp>` 标签而几乎不压缩的「静默对照」就复现了约 90% 的重读减少收益（-62% vs 头条 -63%）**。这印证了 2.4 的结论：提示词与标签文本必须原样保留。
- **模型不会自发解压**：论文明确指出当前规模模型「被明确要求时会用恢复工具，但不会自己想起来调用」。所以对**人**的界面展示不能完全依赖模型调 `decompress`——界面折叠块的原查看必须直接读宿主/上下文的完整记录（零 token），`decompress` 主要服务模型的显式精确查证。
- **失败案例（对工程防护有直接价值）**：
  - 超长会话「压缩饱和死锁」（issue #8536）：积压到阈值的 20 倍（约 103 万 token），nudge 被 OVER-LIMIT 抑制、preflight 没在 400 前救回来，会话报废。教训：ACP 不是免死金牌，宿主界面必须暴露上下文占用率并在高占用时醒目提示，不把「永不截断/永不超窗」当绝对承诺。
  - 无门控重复 `compress` 重试（某基准单次会话 14,735 次 compress）：内核已有 `terminalStreak`、宽容解析与 orphan 保留等机制，但宿主不能把 `compress` 放进 `ask` 审批或自动重试风暴；工具报错必须作为普通工具结果回填，由推理循环自然收束。

### 2.7 部署与复用形态全景

`billion-context` 有三种接法（原生插件自启代理、`bili <host>` 启动器、`baseURL = http://127.0.0.1:8787/bili/<上游URL>` 前缀代理），支持 OpenAI Chat / Responses / Anthropic / Google wire 与 DeepSeek 等自定义 provider。

**本机环境注意**：这台机器 `~/.local/bin/bili` 当前指向的是 **`bilibili-cli`**（uv 安装的 Python 包，实测 `bili --help` 是「bili — Bilibili CLI tool」），**不是** `billion-context`。`billion-context` 的 CLI 名恰好也叫 `bili`（bin 有 `bili` 和 `bili-proxy`）。因此即使做临时代理试用，也必须隔离 prefix 安装（如 `npm install --prefix ~/.local/opt/billion-context billion-context`），用绝对路径调它的二进制，**绝不能用默认全局 bin 覆盖用户现有的 bilibili-cli**。

---

## 三、接入路线对比与选型

| 维度 | 路线 P-A：进程内 QuickJS（`rquickjs`）跑官方 npm `acp-kernel`（**推荐**） | 路线 P-B：Node sidecar 子进程跑官方 `acp-kernel`（备选实现） | 路线 C：纯 Rust 移植 crate `billion-context`（`billion-context-rs`） | 路线 D：官方 `billion-context` HTTP 代理 | 路线 E：Rust 自研压缩逻辑（排除） |
| --- | --- | --- | --- | --- | --- |
| 是否复用上游算法/prompt/schema | **是，官方 npm 原包原样 bundle** | **是，官方 npm 原包** | 部分是第三方移植：工具改名 `acp_compress` 等、提示词与内核版本有漂移 | 是（代理自带） | 否（违规造轮子） |
| 内核版本保真 | npm 正式版 `0.0.101`（可随 npm 升级重打 bundle） | 同左，升级只改 package.json | `0.7.0` 对齐较早内核；`absorb/crush/ccr-store` 节点为**空实现** | 主仓 vendored `0.0.243` | 无 |
| 额外运行时依赖 | **无**：QuickJS 静态链进 Rust 二进制（C 源码由 `rquickjs-sys` 编译） | Node ≥20 子进程（AppImage 需内嵌 Node 二进制，体积 +30MB 级） | 纯 Rust 无外部运行时 | Node ≥20 常驻代理进程 | 无 |
| C 编译依赖 | 需要 cc（nix devShell 已验证有 `/nix/store/...gcc-wrapper/bin/cc` 与 `pkg-config`；Tauri 本身也要 C 工具链） | 无 | 无（`#![forbid(unsafe_code)]`） | 无 | 无 |
| 「`Context` 唯一状态来源」 | **满足**：`infer.db` 存完整 `Context`，`acp.db` 只存投影账本（blocks/ref/快照），不含第二份原文 | 同 P-A（`state` 存在 Rust 宿主侧） | 可满足（`persist::to_json` 落盘） | **不满足**：压缩账本与折叠视图存在代理目录 `~/.local/share/billion-context/`，与 `infer.db` 分离 | 表面满足但自造账本 |
| 对 rig 流式 / reasoning / 工具事件的影响 | 不碰 HTTP wire，只在 `Inference` 请求构造前投影 `Message` 列表，rig 原生流式/工具/reasoning 全保留 | 同 P-A | 同左，但需自写 `CoreMessage` 互转 | 在 HTTP wire 层改写请求并拦截 `compress` loop，rig 的工具重名合并、reasoning signature、工具事件归因都要绕路 | 自行保证，易踩 DeepSeek reasoning 配对坑 |
| 前缀缓存友好性 | 满足（静态 system + 尾部临时 nudge + `tokenSnapshot` 冻结 + 摘要原位 user 载体） | 同 P-A | 内核自带 snapshot，但中文 token 估算偏差大（官方移植 README 自测中文 +46.6%、代码 -31.7%，需另接 `tiktoken-rs`/`tokenizers`） | 最成熟（生产验证），但由代理独占控制 | 需自己实现快照冻结与门控 |
| 与工具策略 / 审批 / 界面块展示集成 | `compress` 是 `infer` 原生 `DynamicTool`，结果与 `iris.tool_event` 直达会话流；上下文自救工具恒 `allow` 不弹审批 | 同 P-A | 同 P-A（工具名变为 `acp_compress` 等，需向用户解释与上游差异） | 代理在内部执行 `compress` loop 并隐藏/改写工具，宿主策略与卡片要另做适配 | 自控 |
| 打包与运维 | AppImage/deb/rpm 单二进制内嵌 bundle（JS 产物约 300KB+桥），无子进程端口/僵尸管理 | 需拉起/守护/回收 Node 子进程与 UDS 权限；对无 Node 用户机器不友好 | Cargo 直接加依赖（注意 crates.io 上的 `billion-context` 包名属于第三方 MoRanYue） | 额外 Node 服务生命周期、自更新、SQLite/MySQL 依赖（`billion-context` npm dependencies 含 `mysql2`） | 长期维护一个分叉内核 |

### 选型结论与「不造轮子」核对说明

- **终态推荐 P-A**：`AcpEngine` trait 定义纯函数式接口（`processTurn` / `applyCompression` / `collectBlockContent` / `search` / `status` / 静态 schema 与 prompt 获取），默认实现 `QuickJsAcpEngine`。
- **同时保留 P-B 作为同 trait 的实现**（`NodeSidecarAcpEngine`）：用于开发期对照验证（证明 QuickJS 与官方 Node 执行结果一致）和 CI 差分测试，默认桌面端不启动它。这样 QuickJS 桥接有任何兼容问题时有一条一键切换的退路，而两者共享全部宿主契约。
- **为什么不选纯 Rust 移植 crate `billion-context = 0.7.0`（`MoRanYue/billion-context-rs`）或 `hanafubuki-agent-compression`**：
  - 按项目硬规则确实评估了它们：`billion-context-rs` 纯 Rust、`forbid(unsafe_code)`、有与 TS 内核的差分测试，工程完成度不错；但①非上游官方维护，版本对齐旧，关键节点空实现；②它把工具改名为 `acp_compress`/`acp_decompress` 等，且裁剪/改写了提示词资产，而上游论文实测表明**提示词哲学与标签文本贡献了绝大部分行为收益**，改名和改写后不能直接继承上游效果；③默认 `CharsPerToken4` 对中文 token 估算误差 +46.6%，驱动 nudge 与压缩门控会明显误判中文对话。
  - 相比之下 `rquickjs` 是通用现成 crate（QuickJS-NG 绑定），不算自研引擎；把官方 `acp-kernel` bundle 放进去执行属于「组合现成实现」，自研的只是进程内 JSON 调用桥和 `rig::Message` 映射。
- **为什么不选路线 D（HTTP 代理）作为终态**：它把「模型实际看到的折叠上下文」和「宿主 `infer.db` 里的原始上下文」拆成两个状态持有者，且 `compress` 在代理内闭环执行，与 Iris 的「上下文唯一来源」「按会话作用域 MCP 与工具事件归因」结构性冲突。它适合作为**不改代码的快速对照基线**（用隔离 prefix 安装、显式会话 header 即可在半天内跑出 token 与缓存命中数据）。

---

## 四、Iris 推理与上下文现状（精确代码核查）

### 4.1 上下文存储与推理循环（已有接缝非常干净）

- `core::Context`（`crates/core/src/context.rs:26`）只包一层 `Vec<rig_core::completion::Message>`。rig 0.47.2 的 `Message` 只有三种变体：`System { content }`、`User { content: Vec<UserContent> }`、`Assistant(AssistantMessage)`；`UserContent` 含 `Text / ToolResult / Image / ...`，`AssistantContent` 含 `Text / ToolCall / Reasoning / Image / Opaque`（`rig-core-0.47.2/src/completion/message.rs:13,177,197`）。`AssistantMessage` 还带 `origin` 与 `stop`（`infer.rs:539` 入栈时写入）。
- `SessionStore`（`crates/core/src/store.rs:167-208`）底层是 `rig-memory` + `rig-sqlite`。保存逻辑：内容相同不写；纯追加走增量 append；**中间有改写/删除时用官方 `Conversation::set_entries` 替换并保留未变位置 Entry id**；并发写冲突由 rig-memory 报 `SessionError::Changed` 拒绝。
- `infer` 会话键：`executor.rs:636` 的 `session_key(principal, card_id, context_id)` 形如 `<主体>!<卡片id>!<contextId>`（转义 + 长度限制 `MAX_SESSION_KEY_BYTES`），不同主体/卡/contextId 完全隔离；`Shared.sessions`（`executor.rs:637-650`）保证**同一 `(主体, 卡, contextId)` 同时只跑一个任务**，第二个直接拒绝「会话 ... 已有任务在运行」——这条互斥对多窗口天然有用。
- `executor.rs:652-658`：空上下文先 push 卡片 `system_prompt`，再 push 本次 `user` 消息；`executor.rs:736-750,789-796,925-930` 通过 `step_hook` 把每个完成 step 的 `Context` 交给单消费者队列串行 `store.save` 落盘。
- `Inference` 推理循环（`crates/core/src/infer.rs:484-595`）：
  - 每轮循环开头构造 `self.request()`（`:601-605` 现在是 `CompletionRequest::from(self.context.messages().to_vec()).tools(...).temperature(...)`）然后 `self.model.stream(...)`。
  - rig 0.47.2 的 `CompletionRequest.chat_history` 类型是 `Vec<Arc<Message>>`，`From<Vec<Message>>` 已实现，因此**把 `request` 改为接收投影后的 `Vec<Message>` 是一行级改动**。
  - 工具通过 `run_tool`（`:617-664`）执行：每次新建 `ToolContext`，注入 `TaskScope`（含 `task_id / context_id / parent_task_id / depth`）与取消句柄，工具失败回填 `DispatchResult::failed` 不中断循环。
  - **现成注入点**：`executor.rs:688-715` 已经在每次任务开始时动态构造原生 `DynamicTool`（`delegate` / `agent_list`）并 `base_tools.extend(native_tools)`。ACP 工具在同一位置构造注入即可复用全部模式（闭包捕获 `Arc` 依赖、重名由 `duplicate_tool` 显式报错、`infer.md:181` 既定规则）。

### 4.2 模型构造与窗口大小缺口

- `core::build_model`（`crates/core/src/config.rs:325-360`）统一用 OpenAI `Route::Chat`（`/chat/completions`），`Provider` 字段只有 `model / base_url / api_key_env / api_key_file / timeout_secs`（`:91-112`），**无上下文窗口大小字段**。
- 配置存于宿主 `config.json` / infer provider（`PUT /api/provider` 管理），设置弹窗是 `iris-app/src/components/model-dialog.tsx`。加 `context_window_tokens: Option<u64>`（默认 128000）是小改动。

### 4.3 自动归档现状

- `config.json` 里有 `archive_threshold`，但代码里**没有任何地方消费它触发自动归档**（仅 `settings_*` 暴露）。
- 顶栏「归档当前话题」走 `POST /api/archive` → 写 `memory/<topic>.md` 后调用 reset 清空 `context_id` 开新上下文。
- 与目标的关系：用户想要的「一个会话持续把所有任务做下去」与「满了就 reset 换新上下文」是冲突的。ACP 原位折叠正好替代「自动 reset 式归档」；`memory/` 保留为跨会话长期知识库。

### 4.4 上下文状态放哪最干净

结论：
- **`infer.db`（`SessionStore` / `Context`）**：唯一保存**对话原文**的地方，纯追加、不改写。这样 `store.save` 永远走增量 append，不会触发 `set_entries` 中段重写，也无 `Changed` 冲突。
- **ACP 账本（`state`：`blocks`、`messageRefs`、`tokenSnapshot`、`nudge`、`stats`）**：是「如何从原文算出当前投影视图的确定性状态」，放 `infer` 自己目录下的 `<数据目录>/infer/acp.db`（独立 SQLite，WAL，0600，父目录 0700），按 `session_key` 一行存 JSON + 校验字段（如 `canonical_len`、最大引用下标），避免和 `SessionStore` 的 `tokio-rusqlite` 连接争锁，也避免把大块账本 JSON 混进界面快照 `conversations/<id>.json`。
- **关闭 CCR（`ccr.enabled: false`）**：不生成第二份原文 `contentStore`，也不注入 `acp_retrieve`。模型或用户要原文时：`decompress` 工具用 `collectBlockContent` 直接从当轮传入的原始消息（来自 `Context`）取回；界面用户点「展开看原文」直接由宿主/接口按块的原始区间读 `Context`（或界面本有的完整消息快照）展示，**零额外模型调用**。
- **重启一致性**：因为 canonical `Context` 只追加，适配层用位置编码 raw id（`u{index}` 及分片后缀）时，重启后从 `infer.db` 读回的消息与 `messageRefs` 完全对齐；`tokenSnapshot` 随 `state` 持久化，重启后标签字节不变。若 `reset` 清了会话，会换发新 `context_id` → 新 `session_key` → 自然启用全新空账本，旧账本不影响新会话。若检测到账本引用的最大消息下标超出当前 `Context.len()`（例如外部直接改了 `infer.db` 日志），宿主执行一次账本重建（清空 `blocks`/`messageRefs` 重新 `processTurn` 并提示用户），**绝不反向篡改 `infer.db` 原文**。

---

## 五、桌面端、会话与 `delegate` 子代理现状

### 5.1 宿主多会话与事件机制

- `ConversationRecord`（`crates/desktop/src/conversations.rs:23-49`）：`{ id: "cv_<hex>", agent_ref, title, context_id, task_id, origin: "local"|"peer", peer_id, peer_name, messages: Vec<ChatMessage>, created_at, updated_at }`，落 `<数据目录>/conversations/<id>.json`（0600），`index.json` 存 `{ active_id, order }`。空库启动自动建一条 `local:iris`「新对话」（`:261-266`）。
- `ConversationRuntime`（`:101-110`）：`{ assistant: Option<ChatMessage>, cancel: Option<Cancel>, running: bool, events: broadcast::Sender<TurnEvent> }`（容量 512）。`ConversationStore::subscribe(id)`（`:468`）已能返回该会话的 `broadcast::Receiver<TurnEvent>`。
- `turn::run_turn`（`turn.rs:24-45`）脱离 SSE 生命周期：SSE 断开只结束 `conversation_stream`，后台任务继续跑并把结果写回 `record.messages`（`turn.rs:63-86`）。
- **事件流盲区**：`POST /api/chat` 返回的 SSE 只订阅 `begin_turn` 那一刻拿到的 receiver，且 `done` 即关闭（`api.rs:307-337`）。如果同一个会话的回合是别处触发的，或者另一个窗口打开同一条会话，没有「纯订阅会话事件」的公开端点（`ConversationStore::subscribe` 目前是内部方法，路由表 `api.rs:26-52` 没有对应 GET 路由）。
- **隐式 `active_id` 回退点**：`api.rs:262`（chat）、`:350`（cancel）、`:388`（旧 `post_reset`）。前端 `App.tsx:601` 在 `legacyMode` 或空 id 时调用 `resetSession()`（`api.ts:216` → `/api/session/reset`）。

### 5.2 Tauri 壳与前端

- `main.rs:128-147`：先跑宿主在独立 tokio 线程（回环随机端口 `127.0.0.1:0`），拿到 `base_url` 后用 `WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url))` 建唯一窗口；macOS 用 `Overlay` 标题栏，Linux/Windows `decorations(false)` 自绘标题栏；进程启动设 `GDK_BACKEND=x11`（有 X11 时，规避 WebKitGTK 分数缩放 bug，子窗口自动继承）。
- `tauri.conf.json`：`app.windows: []`（窗口全由代码创建），`csp: null`。
- `capabilities/default.json`：`windows: ["main"]`，`remote.urls: ["http://127.0.0.1:*"]`，权限 5 条（`start-dragging / minimize / toggle-maximize / is-maximized / close`）。
- **Tauri IPC**：0 个 `tauri::command`，前端纯走 `fetch` HTTP + `lib/desktop.ts` 的 5 条 `@tauri-apps/api/window` 窗口控制 API。这个架构决定了多窗口最干净的做法也是**走回环 HTTP API 让 Rust 侧建窗口**，不需要给远程 URL 开放 `create-webview-window` 等高风险 IPC 权限。
- `RunEvent` 处理（`main.rs:150-154`）：`RunEvent::Exit | RunEvent::ExitRequested { .. }` 一律 `exit_shutdown.cancel()`，随后 `main` 末尾 `shutdown.cancel()` 并等宿主任务 10 秒收尾。多窗口下必须改成「只有真正退出应用时才取消宿主」。
- 前端：React hooks（无 router、无 zustand），`App.tsx` 用 `currentId` + `runtimes: Record<convId, ...>` 缓存多会话；`localStorage` 只存 `iris.sidebar.open`（`:93`）与主题/皮肤，**不存当前会话 id**（当前会话 id 存后端 `index.json.active_id`，`App.tsx` 启动时按列表优先级挑一条）。
- 侧边栏（`iris-app/src/components/sidebar.tsx`）：「本机/远程」radio → 本机智能体单列按钮列表 + 「新建会话」→ 按 `updated_at` 倒序的会话行（无子代理展示、无分组、无标签页）。（注：PRD 写的是 bento 网格，代码 `:156` 实为单列 `flex-col`，顺手在 PRD 中按新设计统一。）
- 内嵌浏览器（`browser-panel.tsx`）：画在当前窗口内的 CDP 画面流面板。多窗口下必须限定只在主窗口使用（否则两个 WebView 同时渲染同一批浏览器实例流并争抢人机接管锁），契约放 PRD。

### 5.3 `delegate` 子代理真实现状（支持多窗口的关键瓶颈）

代码核查结论（与 Scout 只读核对一致）：

1. **执行与隔离**：`delegate` 是 `infer` 原生 `DynamicTool`（`crates/infer/src/delegate.rs:390-465`），参数 `{target, message, context_id?, task_id?}`。本地委派走 infer 自己的 UDS（`delegate.rs:505-560`）调目标卡，metadata 带 `iris.parent_task_id`、`iris.trace_id` 和过滤后的可继承 `iris.mcp`。
2. **主体与上下文**：子任务通过 `iris.parent_task_id` 继承父任务最终归属主体 `owner`（`executor.rs:590-611`），子 `context_id` 不传时由对端新生成，所以子代理上下文键是 `<同一 owner 主体>!<子卡 id>!<子 context_id>`，落在同一个 `infer.db` 里，**物理上与父会话完全隔离**。
   - 推论：父会话主体就是宿主本机用户主体，宿主之后若用同一本机凭据对子 `card_id` + 子 `context_id` 直接发 A2A 消息（`message.context_id = 子context_id`，不带 `parent_task_id`），**命中的是同一个 `session_key`**，等于直接续写该子代理上下文，且自动受 `Shared.sessions` 互斥保护！这是「在弹出的子代理窗口里直接跟子代理对话」能低成本实现的底层基础。
3. **工具继承与界面归因（关键缺陷）**：
   - 子代理继承父会话的 `iris.mcp`（同一个父会话 `scope_token`），宿主 `agent_mcp.rs:194-220` 按 token 查到 `scope.conversation_id`（**父会话 id**），再调 `upsert_tool(conversation_id, ...)`。
   - PRD 曾规划 infer 带 `X-Iris-Task-Id` / `X-Iris-Context-Id` 头供归因，但**全仓库 grep 零命中，代码尚未实现**。`agent_mcp.rs` 只从 `Parts.headers` 读 `Authorization`（`:25-43`）。
   - 因此：① 子代理调宿主 MCP 工具时，工具卡会被塞进**父会话当前正在累积的 `runtime.assistant`**；② 若那一刻 `runtime.assistant` 为 `None`（`conversations.rs:610` `let Some(message) = runtime.assistant.as_mut() else { return; }`），`upsert_tool` **直接静默丢弃这次更新**（虽然 SSE 事件仍 emit，但落盘 `messages` 里没有）；③ 子代理自己的思考与正文**完全不会写进宿主任何 `ConversationRecord`**，它们只作为子 A2A 任务的 artifact/status 在 `delegate` 工具内部消费，最终折叠成 `delegate` 卡的一句返回结果和 `context_id`/`task_id` 摘要（`turn.rs:278-332` 的 `iris.tool_event` 与 `tool-terminal.ts:390-401`）。
   - 前端目前对 `delegate` 卡只显示命令 `delegate <target>` 与结果摘要（目标、`上下文 <id>`、`任务 <id>`），没有可点开的子会话视图。

---

## 六、产品形态取舍分析（供 PRD 定稿的论证）

### 6.1 为什么「一个主会话 + ACP + delegate」成立

- **纯靠多会话**的问题正是用户现在遇到的：上下文分得太碎，人成了「会话调度员」，侧边栏退化成标签页列表；跨会话还无法共享中间结论。
- **纯靠压缩塞满一个会话**也不够：子代理的独立价值在于**执行期的上下文隔离与并行**——子代理尝试 50 次编译错误、读 20 个大文件的过程完全在子上下文里发生，只把结论交回主会话；同时多个子代理可以并发跑（不同 `context_id` 不冲突，受 `Shared.sessions` 按 key 互斥而不互相阻塞）。
- 因此终态分工：
  - **主会话** = 人的统一对话入口 + 长期决策上下文 + 任务分段账本（ACP T1/T2/T3 块）；
  - **子代理** = 主会话按需派生的隔离执行单元（有自己的 `context_id`、自己的 ACP 账本、继承父作用域工具策略）；
  - **独立会话窗口** = 确实需要两条互不相干的上下文并行时的显式工具（不再是默认组织方式）。

### 6.2 子代理弹出窗口里的对话语义（最新定稿：与主会话无差别自由对话）

> 注：本节为早期产品取舍分析记录，其中涉及「建子代理 `ConversationRecord`」「独立 scope 字段」等宿主建模做法**已被上方第 6 条架构拍板取代**。最终实施一律以 `docs/prd/session-workspace.md` 为准：子会话直接用底层 `(agent_ref, context_id)` 访问 `infer`，窗口内与主会话一样自由对话。

原推荐思路（底层直续子上下文的直觉仍然成立）：子代理弹窗里人发消息**直接续写该子代理上下文**（直写子 `context_id` 的 `infer.db` 会话），前端复用同一套 `ChatConversation` 与 `Composer`。

有两种做法，PRD 需选定一种为主并写明边界：

- **直接续写子上下文（推荐）**：子代理弹窗里人发消息，直接作为 user 消息进入该子代理 `(card_id, context_id)` 的 `infer.db` 上下文。
  - 优点：能直接指挥正在干活的子代理纠偏（「别改那个文件，换另一个方案」），符合「独立出来成为一个窗口」的直觉；底层 `session_key` 天然支持。
  - 边界（客观事实，界面不加常驻提示条）：主会话模型不会实时收到你在子窗口里直接说的每句话；它下次用 `delegate(context_id=...)` 续接这个子代理时，子代理会记得这些对话。
  - 权限归属：子代理弹窗直聊时**不能复用父会话 scope token**（否则宿主 MCP 会把工具卡写回父会话窗口，见 5.3）。应为子代理会话记录建立自己的 `LocalConversation(sub_conv_id)` scope，`tool_policy_map` 继承父会话当前策略快照（不升权），`session_allowed` 独立——同时严格遵守现有「本会话始终允许绑定具体会话作用域」的安全规则。
- **备选（不选为主路径）**：弹窗里发消息只是转发给主会话让它 `delegate` 转达——缺点是绕一层、主会话可能改写你的指令、多消耗一轮主会话 token，且如果用户只想单独打磨子代理结果很别扭。可作为用户在子窗口里可选的一个动作（按钮「把这条建议发回主会话」），而不是默认输入行为。

### 6.3 侧边栏的新角色建议

既然不再以「开一堆会话标签」为主，侧边栏应该从「时间倒序会话列表」改为围绕当前主会话的**工作台导航**：

1. 置顶「主工作台」（主会话入口 + 运行/待审批状态 + 当前活跃上下文 token 用量条）。
2. 当前主会话的「任务段」（ACP blocks 列表：topic、层级 T1/T2/T3、摘要首行；点击在会话流中定位/展开原文抽屉，不看模型脸色）与「子代理」（`delegate` 派生树：卡片名、运行/待审批/完成状态、一键弹出窗口按钮）。
3. 「已打开窗口 / 独立上下文」分组：显示当前正开在独立窗口里的会话（点击聚焦）与显式新建的独立会话；老的平铺会话历史收进折叠的「历史会话」区，**不删用户数据、可正常打开和弹出**。
4. 弹出的子窗口默认**不带左侧大侧栏**（精简顶栏 + 面包屑 + 会话流 + 输入框），方便拖宽摆放多屏并排。

### 6.4 留给产品负责人拍板的 3 个问题（PRD 已按推荐默认值写成终态契约）

1. **主会话数量**：推荐「按默认主卡 `iris` 保留一条常驻主会话（启动直达），其他卡仍可新建独立会话，但独立会话不再是默认动作」。若你希望全局任意时刻只有唯一一个主会话、切卡都在主会话里 `delegate`，也可把默认落点固定为这条，契约不变。
2. **子代理弹窗输入行为**：推荐「直接续写该子代理上下文（带边界提示）」，另给「发回主会话」快捷动作。
3. **历史已有会话**：推荐全部保留在「历史会话」折叠区，旧数据零迁移损失；默认主会话复用现有的 `local:iris` 最近活跃会话（或新建一条专属「主工作台」会话）——PRD 取「复用最近活跃的 `local:iris` 本地会话作为初始主会话，用户可指定其他会话设为主工作台」，避免启动冒出两条空会话。
