# session-workspace 并行实施接口契约（供 swarm 编码对齐，非 PRD）

> 本文是并行实施期间三方的**强制接口契约**。产品原则与行为目标见 `docs/prd/session-workspace.md`（纯 PRD）。
> 基线：git tag `0.1.1`（commit `64faee0`）。三方在各自隔离 worktree 中工作，**严禁修改分工外的文件、严禁 `git add`/`git commit`、严禁改动 `Cargo.lock` 或新增 npm/Rust 依赖**。

## 0. 分工与文件所有权（防冲突铁律）

| 角色 | 只允许修改的目录 | 严禁触碰 |
| --- | --- | --- |
| Worker A（core 折叠内核） | `crates/core/**` | `crates/infer`、`crates/desktop`、`iris-app`、根 `Cargo.*` |
| Worker B（后端集成） | `crates/infer/**`、`crates/desktop/**` | `crates/core`（已提供可编译骨架，直接调它的公共 API）、`iris-app`、根 `Cargo.*` |
| Worker C（前端 React） | `iris-app/**`（不新增 package.json 依赖） | `crates/**`、根文件 |

合并顺序：A → B → C（文件集互不相交，无合并冲突）。合并后由父代理统一跑全量测试与联调补修。

---

## 1. `core::compact` 与 `Inference` 公开契约（骨架已写入 `crates/core/src/compact/mod.rs`，签名不得更改）

Worker A 完整实现 `crates/core/src/compact/mod.rs` 中标有 `SWARM-IMPL` 的函数，以及 `crates/core/src/infer.rs` 的 `with_compact` 接入。公共类型与签名已在骨架中定义并通过 `cargo check -p core --offline`：

```rust
pub const COMPACT_TOOL_NAMES: [&str; 4]; // ["compress", "decompress", "search_context", "context_status"]
pub const COMPACT_SYSTEM_PROMPT: &str;

pub struct CompactConfig {
    pub enabled: bool,                    // default true
    pub model_context_limit: u64,         // default 128_000
    pub nudge_start_ratio: f64,           // default 0.45
    pub nudge_growth_ratio: f64,          // default 0.15
    pub keep_recent_turns: usize,         // default 4
    pub min_range_chars: usize,           // default 2000
    pub min_summary_chars: usize,         // default 30
    pub max_summary_chars: usize,         // default 20_000
    pub tier2_suggest_chars: usize,       // default 60_000
    pub max_decompress_chars: usize,      // default 30_000
} // serde(default) + Serialize + Deserialize + PartialEq + Clone + Debug

pub enum CompactTier { T1, T2, T3 }       // serde 值 "T1" | "T2" | "T3"

pub struct CompactBlock {
    pub block_id: String,                 // "b1", "b2"...
    pub tier: CompactTier,
    pub topic: Option<String>,
    pub summary: String,
    pub start_idx: usize,
    pub end_idx: usize,
    pub covered_indices: Vec<usize>,
    pub direct_block_ids: Vec<String>,
    pub active: bool,
    pub folded_chars: usize,
}

pub struct CompactState { pub blocks: Vec<CompactBlock>, pub next_block_id: u64 }

pub fn message_ref(index: usize) -> String; // format!("m{:06}", index)
pub fn estimate_tokens(text: &str) -> u64;
pub fn derive_state(messages: &[rig_core::completion::Message]) -> CompactState;
pub fn render_view(context: &Context, config: &CompactConfig) -> Vec<rig_core::completion::Message>;
pub fn view_token_estimate(context: &Context, config: &CompactConfig) -> u64;
pub fn compact_tools(config: CompactConfig) -> Vec<rig_core::tool::DynamicTool>;
pub fn compact_block_messages(context: &Context, block_id: &str) -> Option<(CompactBlock, Vec<rig_core::completion::Message>)>;

// core::Inference（builder 已存在）：
pub fn with_compact(self, config: CompactConfig) -> Self;
```

### 核心规则契约
1. **原始 Context 永不被折叠改写**：`Inference` 的 `self.context`、step_hook、`into_context`、落盘日志始终是全量追加的原始消息。`already_answered` 检查仍只针对原始 `self.context`。
2. **视图生成**：每次模型请求前（`self.model.stream(self.request()...)` 之前）当 `compact` 为 `Some` 且 `config.enabled` 时，用 `render_view(&self.context, &config)` 的结果生成 `CompletionRequest`；关闭（`None` 或 `enabled == false`）时保持原样。若原始 context 只有头部 system 时不因临时 nudge 破坏非空约束。
3. **工具注入**：开启 compact 时把 `compact_tools(config)` 追加合并进当次工具列表（不污染外部 `self.tools` 的持久语义，在 `run_streaming_with_tools` 内构造合并后的工具表并执行 `duplicate_tool` 检查；若检查重名返回 `InferError::DuplicateTool`）。4 个工具名固定为 `compress`、`decompress`、`search_context`、`context_status`。
4. **ToolContext 注入原始上下文快照**：`run_tool` 里若开启 compact，除现有 `cancel` scope 外，用 `context = context.with_scope(Arc::new(self.context.clone()))` 注入 `Arc<Context>`（运行时 scope，与 `cancel` 同款写法）。4 个工具内用 `context.scope::<Context>()` 取出（返回的引用类型与 `cancel` 一致，解引用为 `&Context`）。
5. **原子回合与保护底线**：
   - `Message::System` 独立单元不折；普通 user 文本消息独立单元；`Message::Assistant` 起始一个回合单元并吞并其后所有含 `ToolResult` 的 `Message::User`（合并为一个完整回合单元）；孤儿 ToolResult 单独保护。
   - `compress` 区间向内收缩到完整落在请求内的单元（`unit.start_idx >= a && unit.end_idx <= b`），排除 system/孤儿/含非文本二进制媒体单元、尾部倒数 `keep_recent_turns` 个非 system 单元、最后一条普通用户文本消息单元、含 `compress` 工具调用的回合、以及已被 active 块覆盖的下标。
   - ref 格式 `m000012`（宽容解析也接受不带前导 `m` 的纯数字或 `bN` 块 id）。
   - 有效原始字符数 `< min_range_chars`、summary 字符数不在 `[min_summary_chars, max_summary_chars]` 内时返回 `{ "ok": false, "errors": [...] }` JSON 文本作为正常工具结果（`ToolOutput` 文本），不用 `Err(ToolExecutionError)` 中断循环（工具执行本身参数 JSON 无法解析才返回 `ToolExecutionError::invalid_args`）。
6. **分层吸收**：新块完整覆盖若干现有 `active` 块（或由 `bN` 块 id 区间指定）时，`tier = min(3, max(子块 tier) + 1)`，`direct_block_ids` 记录子块 id；被完全吞并的旧块在 `superseded_block_ids` 中列出，账本中旧块 `active=false` 但保留。部分重叠的旧 active 块不被重复折叠其已覆盖下标（新块剔除已属旧 active 块的下标，除非该旧块被完整吞并）。
7. **`compress` 成功结果 JSON（作为 ToolOutput 文本内容返回，必须是可 `serde_json::from_str` 解析的 JSON 对象文本）**：
   ```json
   {
     "ok": true,
     "block_id": "b1",
     "tier": 1,
     "topic": "修登录接口",
     "covered_indices": [12, 13],
     "direct_block_ids": [],
     "superseded_block_ids": [],
     "folded_chars": 6120,
     "warnings": []
   }
   ```
   注意 `tier` 序列化为数字 `1|2|3` 还是 `"T1"|"T2"` 均可被重放解析（**规定为数字 `1`/`2`/`3`**，契约写死）。
   `derive_state(messages)` 顺序扫描：建立 `call_id -> tool_name` 索引（`AssistantContent::ToolCall` 的 `call.id`），遇到 `UserContent::ToolResult` 且对应 `call_id` 的工具名为 `compress`、且 content 文本能解析出 `ok == true` 时，按 `block_id` 新建 active 块（从 `covered_indices` 得 min/max start/end，`next_block_id` 推进到最大数字+1），并把 `superseded_block_ids` 中旧块 `active` 置 false。部分失败的 range 不回滚已成功的 block。重放必须幂等且只依赖结果 JSON（不看当前 config）。
8. **视图格式**：
   - 头部 system：若第 0 条为 `Message::System`，复制其内容并在末尾追加 `COMPACT_SYSTEM_PROMPT`（原始 `Context` 不改）；其余 `System` 消息原样保留。
   - 文本标签：未折叠的纯文本 `Message::User`（不含 ToolResult）与 `AssistantContent::Text` 在文本开头加 `[m000012] `（`message_ref(下标)`），`ToolCall` 与 `ToolResult` 不加标签；`AssistantMessage` 克隆保留 origin/stop/reasoning 等字段，只替换文本块的 text。
   - 摘要插入：每个 active 块取 `covered_indices` 中未被钉住/或包含钉住的最小下标位置，插一条 `Message::user(format!("[上下文折叠块 {} · {} · 主题：{}]\n{}\n（需要原文用 decompress(block_id=\"{}\")，检索用 search_context。）", block_id, tier.as_str(), topic_or_默认, summary, block_id))`（`Message::user` 纯文本，role 为 user）。具体插入规则：遍历原始下标 `i`，若 `i` 是某 active 块在 `covered_indices` 中的最小值（锚点），先输出该块的摘要消息；若 `i` 在 covered 中且不等于首条 user 钉住下标则跳过该消息；首条普通用户文本消息下标永不跳过。锚点所在单元为完整原子单元，摘要不会插进 tool_call 与 tool_result 中间（因为工具单元从 assistant 下标开始）。若某 active 块 `covered_indices` 全被覆盖已为空则跳过其摘要。
9. **临时 nudge**：当 `view_token_estimate` 估算达到 `model_context_limit * nudge_start_ratio` 且满足增长门控（纯函数判定：当前未被覆盖的可压区间总字符数超过阈值——若无上次 `compress`，首次超过窗口估算阈值的一定比例即触发；有过 `compress` 后需距上次 `compress` 位置之后累计新增文本字符估算 token 数达到 `model_context_limit * nudge_growth_ratio`），在视图最后追加一条临时 `Message::user`（文案固定中文「【上下文整理提示】…」附当前前 5 个可压区间 `m000012..m000035` 列表，不透露百分比），不写回 `Context`。
10. **`compact_block_messages(context, block_id)`**：返回 `(block.clone(), 该 block.covered_indices 对应的原始 Message 按原顺序克隆列表)`。

### 4 个工具的 ToolOutput 形态约定（供 Worker B 发 `iris.tool_event` 解析）
- 4 个工具成功返回的 `ToolOutput` 首 content 为**纯 JSON 文本**（`ToolOutput::text(serde_json::to_string(&value_json)...)` 或 `ToolOutput::from_json` 以序列化成 JSON 对象为准——Worker A 统一用 `ToolOutput::text(json_string)` 保证 `ToolResult.content` 里是 `ToolResultContent::Text` 且 `text` 是 JSON 字符串）。失败返回 `{ "ok": false, "errors": [...] }` 文本 JSON。
- `compress` 输出含上述 `block_id`/`topic`/`folded_chars`/`tier`（若一次传多个 range：返回 `{ "ok": true, "blocks": [ ...单块对象... ], "errors": [...], "warnings": [...] }`；**为了重放与解析统一，建议 `compress` 每次范围数组循环调用单块应用，返回顶层带 `"blocks": [...]` 数组以及顶层兼容字段：若恰好 1 个块则顶层也直接平铺 `block_id`/`tier`/`covered_indices`/`superseded_block_ids` 等字段**，契约规定：**输出顶层固定平铺 `blocks` 数组，重放时遍历 `blocks` 数组逐块应用**！修正契约：为支持一次多区间，规定 `compress` 成功结果 JSON 格式统一为：
  ```json
  {
    "ok": true,
    "blocks": [ { "block_id": "b1", "tier": 1, "topic": "...", "covered_indices": [12, 13], "direct_block_ids": [], "superseded_block_ids": [], "folded_chars": 6120 } ],
    "errors": [],
    "warnings": []
  }
  ```
  `derive_state` 重放遇到 `ok == true` 时遍历 `blocks` 数组按顺序应用每个块。`ok` 在有至少一个块成功时为 `true`，全失败为 `false`。
- `decompress` 输出 `{ "block_id": "...", "tier": "T1", "topic": "...", "summary": "...", "text": "...", "truncated": false }`。
- `search_context` 输出 `{ "results": [...] }`；`context_status` 输出 `{ "view_tokens_estimate":..., "model_context_limit":..., "usage_ratio":..., "active_block_count":..., "folded_chars_total":..., "compressible_ranges": [{"start_ref":"m000012","end_ref":"m000020","chars":123}] }`。

---

## 2. `infer` 集成契约（Worker B 实现）

1. **Compact 配置与开关**：
   - 在 `crates/infer/src/executor.rs` 的 `Shared` 结构体新增字段 `pub compact_config: std::sync::RwLock<core::compact::CompactConfig>`，在 `Shared::new` 初始化为 `CompactConfig::default()`（默认 `enabled: true`）。提供 `pub fn set_compact_config(&self, config: core::compact::CompactConfig)` 方法写入该锁。
   - 在 `run_task` 构造 `Inference::new(model, context)` 处（`executor.rs:790` 附近），读取 `agent`/`shared.compact_config` 当前配置 clone：若 `enabled` 为 true 则链式调用 `.with_compact(compact_cfg)`（否则不调用）。注意每个新任务读取最新配置（宿主改配置后新回合立即生效）。卡片可通过 metadata 或配置关闭的不做额外字段，统一走全局开关（所有会话默认开启）。
2. **折叠工具 `iris.tool_event` 事件上抛**：
   - 在 `executor.rs` 现有 `on_tool` 闭包（`:913` 附近，参数 `result: &rig_core::completion::message::ToolResult`）中，当 `COMPACT_TOOL_NAMES.contains(&result.name.as_str())` 时，额外向 `sender` 发送带 `META_TOOL_EVENT`（`core::protocol::META_TOOL_EVENT`）metadata 的 `StatusUpdate`（复用 `tool_event_update` 或 `status_update` 现有函数），JSON 格式与 `delegate.rs` 的 `emit` 完全兼容：
     `{"id": result.call 的字符串形式, "name": result.name.as_str(), "state": if result.is_error {"output-error"} else {"output-available"}, "input": {"tool": result.name.as_str()}, "output": <解析后的 output JSON 或摘要>, "errorText": <若 is_error 则错误文本摘要>}`
     注意 `id` 必须与模型工具调用 id（即 `ToolResult` 的 `call`）字符串一致，使前端 `ToolPart` 按 `id` 配对。`output` 放解析后的 JSON 值（其中 `compress` 含 `blocks` 数组或 `block_id`），若太长可只放 `{ "block_id": ..., "blocks": [...精简摘要...] }`（截掉 `covered_indices` 大数组以控制事件体积，`output` 中保留 `block_id`/`blocks`/`folded_chars` 供前端展示「查看块原文」按钮）。
3. **本机 principal 公开辅助**：在 `crates/infer/src/server.rs` 或 `lib.rs` 添加并导出 `pub fn local_principal_for_token(token: &str) -> String`，内部复用现有 `token_principal(token.as_bytes())` 转为字符串（例如 `format!("{:?}", ...)` 不行，用 `token_principal` 内部 `Principal` 的字符串字段或 Display——确保输出就是 `token:<sha256前8字节hex>`，与 HTTP Bearer `tokens.infer` 调用时的 principal 一字不差）。
4. **MCP 请求头透传（归因工具卡与审批）**：
   - 在 `executor.rs` 的 `effective_tools`（把请求 `META_MCP` 解析成 `Vec<McpConfig>` 的位置）中，对每个 `McpConfig`，若它是本机回环地址（`url` 的 host 是 `127.0.0.1` 或 `localhost`）则在其 `headers` 里插入 `"X-Iris-Context-Id": <当前任务 context_id>` 与 `"X-Iris-Task-Id": <当前任务 task_id>`（仅回环 URL，公网 MCP 不插）。在 `ctx` 里取当前 `task_id`/`context_id`（`ctx.task_id` / `ctx.context_id` 或任务上下文里的值）。

---

## 3. 宿主（`crates/desktop`）HTTP 与 SSE 精确契约（Worker B 实现，Worker C 调用）

### 3.1 窗口与 Workspace

- `GET /api/workspace` → 200 JSON：
  ```json
  {
    "main_conversation_id": "cv_...",
    "compact": { /* core::compact::CompactConfig 的 JSON，snake_case 字段，同 Rust serde */ },
    "open_windows": [ { "label": "win-s_ab12cd34ef56", "agent_ref": "local:iris", "context_id": "ctx..." } ]
  }
  ```
  - `main_conversation_id` 由后端确定并持久化到 `config.json` 新增字段（如 `workspace_main_conversation_id: Option<String>`，`#[serde(default)]`）：若为空或指向已不存在的会话，选一条未归档（`!archived`）`origin == "local"` 且 `agent_ref == "local:iris"` 的最近更新会话，没有则用 `local:iris` 新建一条标题「主工作台」，落盘保存。
- `PUT /api/workspace/compact` body 为完整或部分 `CompactConfig` JSON（serde `#[serde(default)]` 接收部分更新——解析 `CompactConfig` 前与当前配置合并）→ 保存进 `config.json` 并调用 `infer` `Shared::set_compact_config` 同步到推理运行时 → 200 `{"ok": true, "compact": {...}}`。
- `POST /api/windows` body `{"agent_ref": "local:...", "context_id": "非空字符串"}`：
  - 校验 `context_id` 非空且不含控制字符（长度 <= 128）；`agent_ref` 非空（以 `local:` 或 `peer:` 开头，或裸卡 id 规范化为 `local:<id>`——响应里返回规范化后的 `agent_ref`）。
  - label = `"win-s_" + sha256_hex(format!("{agent_ref}!{context_id}"))[..12]`。
  - 若宿主注入了 `WindowManager`（桌面 Tauri 模式）：已存在该 label 窗口则 `set_focus()` 返回 `created: false`；不存在则用 `WebviewWindowBuilder` 在 main 线程创建（label 为该 label，URL 为 `{base_url}/?window_role=conversation&window_label={label}&agent_ref={url编码agent_ref}&context_id={url编码context_id}`，`inner_size(920,760)`，`min_inner_size(600,460)`，`decorations(false)`（全平台统一无边框自绘）），标题为会话目标名。
  - 无 `WindowManager`（无头测试/serve_headless）：返回 `501 {"error": "无头模式不支持桌面窗口"}`（参数非法仍先返回 400）。
  - 成功 200 `{"label": label, "created": bool, "agent_ref": norm_agent_ref, "context_id": context_id}`。
- `POST /api/windows/focus` body `{"label": "main" 或已有 label}`（可选 `open: {"agent_ref":..., "context_id":...}`）→ 若目标窗口不存在且 label == "main" 则重建主窗口（可带 `open` 参数）；存在则 `set_focus()`，若给了 `open` 记入内存 `window_directives`（在 `GET /api/workspace` 响应加 `"window_directives": [{"label":..., "agent_ref":..., "context_id":..., "seq":N}]` 字段）→ 200 `{"ok": true}`。无头模式返回 501。
- `GET /api/windows` → 200 `{"windows": [...同 workspace.open_windows], "main_open": true/false}`（无头模式返回 `{"windows": [], "main_open": false}` 200，不报错方便前端轮询统一）。

### 3.2 统一底层会话接口（副窗口、主窗口「在此查看」子会话共用）

路径中的 `{context_id}` 为 URL path 段（后端 axum Path 自动 URL 解码），查询参数 `agent_ref` 必传。

- `GET /api/contexts/{context_id}?agent_ref=<ref>` → 200 返回 `ContextSnapshot` JSON：
  ```json
  {
    "agent_ref": "local:xxx",
    "context_id": "ctx...",
    "messages": [ /* 现有 ChatMessage JSON: {"id":"...","role":"user|assistant","parts":[...]} */ ],
    "compact": {
      "enabled": true,
      "model_context_limit": 128000,
      "view_tokens_estimate": 1234,
      "usage_ratio": 0.0096,
      "blocks": [
        { "block_id": "b1", "tier": "T1", "topic": "主题或null", "summary": "完整摘要", "summary_preview": "前100字", "folded_chars": 3000, "start_ref": "m000012", "end_ref": "m000040" }
      ]
    },
    "running": false,
    "pending_approvals": 0
  }
  ```
  - 本地 `local:<card_id>`：用 `infer::local_principal_for_token(state.infer_token)` 与 `infer::executor::session_key(principal, card_id, context_id)` 计算键，从 `state.session_store`（宿主在 `build_infer` 时 clone 一份 `SessionStore` 存入 `HostState.session_store`）`load(&key)` 得到原始 `Context`，将其消息按规则转换成 `ChatMessage`（`MessagePart` 用 `type: "text" | "reasoning" | "tool"` kebab-case tag 与现有 `session.rs` 完全一致，Tool 的 `state` 用 `ToolState` 序列化值如 `"output-available"`/`"output-error"`）：相邻 assistant 消息合并（或每条 assistant 一段均可，但 tool result 必须回填到对应 `id` 的 Tool part 的 `output`/`state`），跳过头部 system。`compact` 由 `core::compact::derive_state` 与 `view_token_estimate` 计算得出（即使折叠开关关闭也计算 blocks 供展示，`enabled` 字段标实际开关）。`running` 为该 `context_id` 在 `ContextChannels` 中是否有活跃回合（直聊 `running` 或发现非终态任务）。
  - 若 `Context` 为空：返回 `200` 且 `messages: []`（不返回 404，方便新会话先开窗口再发第一条消息）；仅当 `agent_ref` 参数缺失或为空时返回 400。
  - 远端 `peer:...`：返回 200 基础空消息或从该上下文已知任务/快照拉取的消息（本地无 `Context` 时不 panic、不 500）。
- `GET /api/contexts/{context_id}/events?agent_ref=<ref>` → SSE 流（`axum::response::sse::Sse` + 15s keep_alive）：
  - 首帧 `event: snapshot`，`data` 为 `ContextSnapshot` JSON + `"seq": <N>`；
  - 后续事件 `event` 字段名为 `text` / `reasoning` / `tool` / `approval` / `snapshot` / `done` / `title`，`data` 为 JSON 字符串，每条都含 `"seq": <递增整数>` 与 `"context_id": "<context_id>"`。
  - 增量 payload 格式与现有聊天流完全兼容（前端复用 `applyChatEvent`）：`text`/`reasoning` 为 `{"delta":"...","seq":k,"context_id":"..."}`；`tool` 为 `{"id":"...","state":"...","name":"...","input":...,"output":...,"errorText":...,"approval":...,"seq":k,"context_id":"..."}`；`approval` 与宿主现有 approval 事件同结构并加 `seq`/`context_id`。
  - `snapshot` 事件在回合结束、或新任务流接入需要对齐时发送：`data` 与 `GET` 快照一致并含 `"seq"`（`messages` 里包含当前累积的流式 assistant）。前端收到 `snapshot` 就全量替换视图。
  - `done` 事件：`{"context_id":"...","seq":k}`（可能带 `"cancelled": true` 或 `"error": "..."`）。
  - **seq 防重契约**：宿主用一个按 `context_key` 索引的 `std::sync::Mutex` 保护频道状态（`seq` 计数器、`broadcast::Sender`、`live_assistant` 缓冲），「递增 seq + send 事件」和「构造 snapshot（含当前 seq）」在同一锁内完成；客户端收到 `seq <= lastSeq` 的非 snapshot 事件忽略（或由 `snapshot` 自然重置 `lastSeq = snapshot.seq`）。断线重连会再收首帧 `snapshot` 全量恢复。
- `POST /api/contexts/{context_id}/chat` body `{"agent_ref": "...", "text": "非空字符串"}`：
  - 直接以 `{context_id}` 作为 A2A `message.context_id` 向目标卡发流式消息（后台 `tokio::spawn` 执行，HTTP 立即返回 200 `{"ok": true}`，渲染走 `/events` 订阅流）。
  - 本地卡：用本机 `infer_token` 对该卡 A2A `Call`（`streaming(true)`），携带该窗口会话对应的 scope MCP 配置（scope 用 `ctx:<hash>` 作为 `LocalConversation` 的字符串 id 注册到 `ScopeRegistry`——不改 `ScopeRegistry` 结构，策略从父会话或全局默认复制，不升权）；消费 A2A 流时往该 `context_id` 的 `ContextChannels` 频道写 `text`/`reasoning`/`tool`/`done`/`snapshot` 增量与缓冲（**不写 `ConversationStore` 的 `cv_...` 记录、不创建任何新 `ConversationRecord` 文件**）。
  - 远端 `peer:`：若支持出站 A2A 客户端则同样直连；实现复杂度大时允许明确返回 400 说明（优先保证本地主/子会话链路完整正确）。
  - 同一 `context_id` 已有活跃回合在跑时返回 409 `{"error":"该会话正在回复中"}`。`context_id` 同时被 `delegate` 调用占用时由 `infer` `Shared.sessions` 互斥返回错误并广播为 `error` 提示文本事件后接 `done`。
- `POST /api/contexts/{context_id}/cancel` body `{"agent_ref": "..."}` → 取消该 `context_id` 当前活跃回合（本地直聊 cancel token，及对 `ListTasks` 查到的该上下文非终态任务发 A2A `CancelTask`）→ 200 `{"ok": true}`。
- `GET /api/contexts/{context_id}/compact/{block_id}?agent_ref=<ref>` → 只读返回 200 `{"block_id":"...","topic":...,"summary":"...","messages":[ChatMessage...]}`（从 `session_store.load` 原始 `Context` 经 `compact_block_messages` 切片后转换为 `ChatMessage`）；块不存在返回 404。

### 3.3 现有主窗口接口的精确修改（Worker B）

1. `POST /api/chat` 与 `POST /api/chat/cancel`：body 的 `conversation_id` 改为**必填**（缺失或空字符串返回 400 `{"error":"conversation_id 必填"}`），删除 `.or_else(|| state.conversations.active_id())` 回退。
2. 删除 `POST /api/session/reset` 路由和 `post_reset` 函数（前端也不会再调它）。
3. `POST /api/archive` 保留路径（检查原 handler 参数：`{topic?, content?, title?, ...}` 以原代码为准）：改为只把内容写入 `memory/` 长期记忆并返回 200 `{"ok": true, "context_reset": false}`，**不再调用 reset / 清空会话 `context_id` 与 `messages`**。若上游已有归档相关测试，更新测试断言为新语义。
4. 移除 `AppConfig.archive_threshold` 字段以及 `tools.rs` 中 `settings_get`/`settings_set` 对 `archive_threshold` 的暴露与修改逻辑；同步更新 `config.rs` / `tools.rs` 里包含 `archive_threshold` 的单元测试，保持 `cargo test` 全绿（`config.json` 旧文件含该字段时 serde 忽略不报错——确保 `AppConfig` 不 deny_unknown_fields）。
5. `agent_mcp.rs`：在 `run_scoped_call` 发工具/审批事件的位置（或包装一层 emit_tool 出口），若请求 `Parts` 里带 `x-iris-context-id` 头，则额外把对应的 `tool`/`approval` 事件推入 `ContextChannels` 对应 `context_id` 的频道（**原有 `ConversationStore` 写入逻辑保持不变**以免破坏现有测试；审批批准 `post_approval` 成功后也广播一条更新事件到该上下文频道）。
6. `HostState` 新增字段（Worker B 自己维护 `state.rs` 与 `host.rs` 初始化）：
   - `pub session_store: core::store::SessionStore`（在 `host.rs` 的 `build_infer` 中 `store.clone()` 传出来，或直接把 `SessionStore::open(&config.db)` 的克隆句柄存进 `HostState`——确保它与 `infer` 用的是同一个 `infer.db` 文件与权限）；
   - `pub window_manager: Option<Arc<dyn crate::windows::WindowManager>>`；
   - `ContextChannels`（放 `state.rs` 或新模块 `context_channels.rs`，内部 `Mutex<HashMap<String, Arc<ContextChannelInner>>>`）。
   - `HostOptions` 新增 `pub window_manager: Option<Arc<dyn crate::windows::WindowManager>>`（注意 `Default`/`from_env` 初始化处补字段，包括 `examples/serve_headless.rs` 里构造 `HostOptions` 的地方补 `..` 或显式 `window_manager: None`——检查所有构造 `HostOptions` 字面量的位置都补齐字段，保证编译过）。
7. Tauri 壳（`crates/desktop/src/main.rs`）与 `windows.rs`：
   - `main.rs` 的 `setup` 中创建 `main` 窗口时**注入 `WindowManager` 到宿主**：由于宿主在 setup 之前已经在独立 tokio 线程启动（`host::run` 先跑在后台拿 base_url），把 `AppHandle` 传给 `HostOptions` 有困难——解决：`HostOptions` 不传 AppHandle，而是传一个 `Arc<dyn Fn() -> Option<Arc<dyn WindowManager>>>` 或一个共享槽 `Arc<std::sync::OnceLock<Arc<dyn WindowManager>>>`（`HostOptions.window_manager_slot: Option<Arc<std::sync::OnceLock<Arc<dyn WindowManager>>>>`）：宿主先起（槽为空则窗口 API 暂时 503/501），Tauri `Builder::setup` 里拿到 `app.handle()` 后用 `app.manage(...)` 或直接创建 `TauriWindowManager` 塞进 `slot`；`main` 窗口也可在 `setup` 中按 `windows.rs` 的共用 builder 创建。简单方案：`HostOptions` 加 `window_manager: Option<Arc<dyn WindowManager>>` 用**延迟启动宿主**——`main()` 先建 `tauri::Builder`，在 `setup` 里拿到 `AppHandle` 后再 spawn 启动宿主线程/任务？但宿主是在 tokio runtime 线程里跑的，最小改动方案：建一个 `Arc<OnceLock<Arc<dyn WindowManager>>>` 在启动宿主前传给 `HostOptions`，`setup` 中 `slot.set(Arc::new(TauriWindowManager::new(app.handle().clone())))`，路由 handler 每次从 `OnceLock.get()` 取 `WindowManager`（未 set 视为桌面未就绪返回 503 或按无头 501）。Worker B 选这个或等价干净方案，保证 `cargo test` 无头路径可测。
   - `ExitRequested` / `Destroyed` 退出规则按纯 PRD：非最后窗口关闭不退宿主、最后窗口关闭或显式退出才 `shutdown.cancel()`。注意上游 `0.1.1` 的 `main.rs` 主窗口是 `decorations(false)`（全平台自绘框）——副窗口也用 `decorations(false)`。

---

## 4. 前端契约与行为要点（Worker C 实现，严格匹配上面第 3 节路由与 JSON）

- `iris-app/src/lib/api.ts` 新增封装（所有 fetch 检查 res.ok，错误抛带中文 message）：
  - `getWorkspace(): Promise<{ main_conversation_id: string; compact: CompactConfig; open_windows: OpenWindowInfo[]; window_directives?: WindowDirective[] }>`
  - `updateCompactConfig(patch: Partial<CompactConfig>): Promise<...>`（`PUT /api/workspace/compact`）
  - `openSessionWindow(ref: { agent_ref: string; context_id: string }): Promise<{ label: string; created: boolean; agent_ref: string; context_id: string }>`（`POST /api/windows`；501 时抛出带「无头模式」信息的错误让 UI 轻提示）
  - `focusWindow(label: string, open?: { agent_ref: string; context_id: string })`（`POST /api/windows/focus`）
  - `listOpenWindows()`（`GET /api/windows`）
  - `getContextSnapshot(agentRef: string, contextId: string): Promise<ContextSnapshot>`（`GET /api/contexts/{encodeURIComponent(contextId)}?agent_ref=...`）
  - `sendContextChat(agentRef: string, contextId: string, text: string)`（`POST /api/contexts/{id}/chat`）
  - `cancelContextChat(agentRef: string, contextId: string)`（`POST /api/contexts/{id}/cancel`）
  - `getContextBlock(agentRef: string, contextId: string, blockId: string)`（`GET /api/contexts/{id}/compact/{blockId}?agent_ref=...`）
  - 新增 `subscribeContextEvents(agentRef, contextId, handlers): () => void`（用 `fetch` + 现有 `parseSse` 读 `/api/contexts/{id}/events?agent_ref=...`，自动重连，支持 AbortSignal 取消）。
- **窗口 URL 参数约定**（与后端生成的 URL 一致）：
  - 副窗口：`window_role=conversation`、`window_label=<label>`、`agent_ref=<...>`、`context_id=<...>`；
  - 主窗口：无参数或 `window_role=main`。`App.tsx` 初始化时若是副窗口模式，渲染统一的 `ContextSessionView`（新组件 `iris-app/src/components/context-session-view.tsx`，复用现有 `ChatConversation`/`Message`/`Tool`/`Reasoning`/`Confirmation` 或 `conversation.tsx` 中导出的渲染组件、`Composer` 输入框组件、`Context` 用量组件；内部订阅 `/events` 并按 `seq`/`snapshot` 规则渲染 `ChatMessage` 列表，底部放 `Composer` 支持发送与停止，处理工具卡上的审批点击调现有 `postApproval`）。副窗口顶部用现有 `window-frame.tsx` / 自绘顶栏（macOS 红黄绿灯/右边窗口按钮沿用 `desktop.ts` 函数），标题为会话目标名/上下文短 id，并提供「主窗口打开」或「返回主工作台」聚焦主窗口按钮（`focusWindow("main", ...)`）。
- **主窗口主会话逻辑保持兼容 0.1.1**：
  - 现有 `App.tsx` 对 `ConversationRecord`（`cv_...`）的多会话缓存、`title` SSE 即时标题事件处理、`archived` 软归档/取消归档、`new-conversation-dialog.tsx` 选择智能体弹窗、头像显示全部**保留不删**！
  - 仅把侧边栏改成主工作台导航（新 `sidebar.tsx` 或重构现有 `sidebar.tsx`）：
    - 置顶「主工作台」项（`main_conversation_id` 对应会话，显示其标题/运行状态点/上下文占用可选）；
    - 当前查看会话的「任务段」（`getContextSnapshot` 返回 `compact.blocks` 或当前会话 context_id 的块列表，点击调 `getContextBlock` 弹 Dialog 展示原文）与「子代理」（从当前会话消息里的 `delegate` 工具卡解析出 `target`/`context_id` 去重列出，每行有「新窗口打开」按钮调 `openSessionWindow`）；
    - 「已打开窗口」与「新建独立会话」入口（新建仍用现有选择智能体弹窗或当前选定卡，调 `POST /api/conversations` 后主窗口打开，或创建后若拿到 `context_id` 可调 `openSessionWindow`——新建空会话还没 `context_id` 时先建普通会话并在主窗口打开，弹窗提供「创建后弹出窗口」选项则提示首轮对话后可独立开窗，避免没有 context_id 开不了窗）；
    - 可收起的「历史会话（含已归档分组/入口）」与「远程」列表，**保留上游软归档按钮与已归档查看/取消归档功能**（历史会话行上可同时有「新窗口打开」小图标，当该会话有 `context_id` 时可用，无 `context_id` 时禁用或隐藏）。
  - `POST /api/chat` 发送必须带显式 `conversation_id`（检查前端 `sendMessage` 确保永远传非空 `conversationId`）；`cancelChat` 也传显式 `conversation_id`；删除 `api.ts` 的 `resetSession` 与 `App.tsx` 对它的 import 和调用分支，统一用 `resetConversation(id)`。
- **`delegate` 卡片按钮**（在 `conversation.tsx` 的工具卡渲染处为 `name === "delegate"` 的工具卡增加操作区）：
  - 按钮「新窗口打开」：解析卡片 `output`（注意 `output` 可能是字符串 JSON 或对象，做一个宽容解析 `parseDelegateOutput`）里的 `context_id`，目标 `agent_ref` 从 `input.target` 规范化（裸 id → `local:<id>`）或 `output.agent_ref`；有 `context_id` 直接调 `openSessionWindow`；没有则标记本地 pending 状态（可在卡片内用 React state，按钮显示「打开中…」），监听父组件传入/上下文中的会话更新，等该卡片 `context_id` 出现自动开窗（或轮询当前会话快照直到拿到该卡片 `context_id`，15s 超时取消并提示）。该按钮逻辑写成可测试的纯函数/辅助模块加 `node --test` 单测。
  - 按钮「在此查看」（仅当已有 `context_id` 时可用）：调 `App` 传入的回调在主窗口切到 `ContextSessionView`（主窗口内查看该 `agent_ref`/`context_id`，顶部有「返回主会话」按钮）。
- **测试**：为纯逻辑（`delegate` 输出解析、`SessionRef` URL 参数序列化/反序列化、`snapshot`+`seq` 去重应用逻辑等）写 `node --test` 测试文件并跑通；`npm run build`（含 tsc）必须通过。
