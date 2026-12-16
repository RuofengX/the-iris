# rig 上下文存储自定义到数据库调研

> 历史调研：本书记录当时的调研结论；当前实现与决策以代码和 [`overview.md`](overview.md) 为准。

日期：2026-12-15。基线：`master 8efb8c3`，`rig-core 0.46.0`。只读查源码（本地 cargo 缓存与 crates.io 0.46.0 包），未修改代码、未编译验证新依赖。

## 结论

能，而且 rig 官方已经有一整套面向数据库的持久化层：

1. **rig-core 本身不管持久化**。`CompletionRequest` 只吃消息切片，`Message` 与 `Conversation` 都可 serde；存哪里由宿主决定。当前 `core::Context` 就是自己抽的 `TextStore`（JSONL 文件 / 内存）。
2. **官方持久化 crate 是 `rig-memory` 0.46.0**（MIT，与当前 `rig-core 0.46.0` 配套）。它把会话存储抽象成 `Store` / `AsyncStore`，文档明确写着 `load_async`/`save_async` 可把会话存进任意 `AsyncStore`，**“such as a database or IndexedDB”**。
3. **官方已有现成数据库实现**：
   - `rig-sqlite 0.46.0`，启用 `memory` feature 后提供 `SqliteSessionStore`（`impl AsyncStore`）；
   - `rig-postgres 0.46.0`，启用 `memory` feature 后提供 `PostgresSessionStore`（`impl AsyncStore`）；
   - 另有 `rig_memory::conformance::check_store` 测试套件校验自定义 Store 是否满足契约。

所以回答是：**可以自定义到数据库，优先复用 `rig-memory` + 官方 SQLite/Postgres 实现；也完全可以自己实现 `Store`/`AsyncStore` 接任意数据库（如 MySQL）或现有 SQLite 库。**

## 1. rig-core 0.46 的上下文模型与存储协议

源码：`rig-core-0.46.0/src/conversation/`、`src/completion/history.rs`、`src/completion/request.rs`。

- `Conversation` 是消息与元数据的容器，`Serialize`/`Deserialize` 的 serde 形式就是完整状态快照（entries、saved asides、halt、next ids）；从 serde 读回的值 `Lineage::DETACHED`，继续不了任何日志，首次保存会整体写出（`conversation/mod.rs:80-82,1190-1215`）。
- 每次编辑生成 `Change`（`Push`/`Splice`/`Halt`/`Aside`/`Reset`），带 `ChangeRecord { change, by, at }` 记录在 outbox：
  - `unsaved()` / `take_unsaved()` 取出未保存的变更；
  - `apply(&ChangeRecord)` 把日志里的变更原样应用到会话；
  - `continues(lineage, changes)` 校验“这个值确实接着那条日志”，`continue_log(lineage, changes)` 在加载/保存后登记版本；
  - `Lineage::fresh()` 由 store 给新日志生成令牌（`conversation/lineage.rs`）。
- 也就是说：rig-core 已经把“可持久化的会话 = 状态快照 + 追加变更日志”的协议准备好了，但**不实现任何存储**；store 自己决定日志放文件、SQLite 还是别的库。
- 另外 `completion/history.rs::adapt` 只负责把历史适配到目标模型的输入形态，不涉及存储。
- `rig-core::vector_store` 是向量检索的 `VectorStore` trait（另一个概念），不是对话历史存储。

## 2. rig-memory 0.46.0：通用存储抽象

源码：`rig-memory-0.46.0/src/lib.rs`、`store.rs`、`session.rs`、`format.rs`（crates.io）。

- 依赖：`rig-core 0.46.0`（default-features=false）、serde、serde_json、sha2、base64、memchr、thiserror；features：`default = []`、`fs`（启用 `DirStore`/`DirFiles`）、`test-utils`（`conformance`）。
- 对外 API：
  - 同步：`load(&store, name) -> Conversation`、`save(&store, name, &mut Conversation)`、`history`、`as_of`、`rewrite`、`load_images` 等；
  - 异步：`load_async(&store, name).await`、`save_async(&store, name, &mut Conversation).await`（适合数据库/网络/IndexedDB）；
  - `Session`、`Writer`、`recent`、`CompactionPolicy`、`apply_summary`、`undo_summary`、`estimate_tokens` 等；
  - 测试：`conformance::check_store(&a, &b).await`。
- `Store` / `AsyncStore` 接口（`store.rs`）：
  - `Files`：`write_file`、`append_file`、`read_file`、`remove_file`、`files`（内容寻址 blob 和 plugin 文件等）。
  - `Store: Files`：`logs`、`read_log`、`append_log(name, len, bytes)`、`replace_log(name, len, bytes)`、`destroy`。
  - `append_log`/`replace_log` 的 `len` 是写入者读到的日志长度：**检查与写入必须是一个原子步骤**（SQL 可用条件更新，如 `UPDATE ... WHERE octet_length(bytes) = $len`），长度不符返回 `LogWriteError::Changed`；这是并发写防丢更新的关键。`AsyncStore` 是同一套语义的异步版本（本地 `Store` 自动实现 `AsyncStore`）。
  - 错误约定：读不存在的日志/文件返回 `io::ErrorKind::NotFound`；名字经 `check_name`/`check_log_name` 拒绝路径穿越。
- 存储格式 `FORMAT = "rig-session/4"`：每个 agent 一个日志，外加一个 `session` 日志，格式是每条记录一行 JSON（`Stamp { n, seq, t }` + header / state / change / retired）；写入时字符串经 `rig_core::redact::json_text` 脱敏，防止密钥落到日志。
- 现成实现：`MemoryStore`（内存）、`DirStore`（feature `fs`，目录/文件）、`Files`/`DirFiles`/`PluginFiles`；以及官方的 SQLite / Postgres store（见下）。
- 与 `rig-agent 0.46.0` 集成：builder 提供 `.memory(store: impl rig_memory::AsyncStore)`（`rig-agent-0.46.0/src/agent/builder.rs:412-438`）。本项目 `core` 用自己的 `Inference` 循环，没有用 `rig-agent`，需要在每轮前后调用 `load_async`/`save_async`，或把 `Context` 改成基于 `Conversation` + `rig-memory`。

## 3. 官方数据库实现

### rig-sqlite 0.46.0（MIT）

- `Cargo.toml` feature：`memory = ["dep:rig-memory"]`；`src/lib.rs` 在 `memory` 开启时导出 `SqliteSessionStore`。
- `SqliteSessionStore::open(conn: tokio_rusqlite::Connection) -> io::Result<Self>`；打开时创建三张 `rig_memory_*` 表，不碰库里其他表：
  - `rig_memory_logs(name TEXT PRIMARY KEY, len INTEGER)`
  - `rig_memory_log_chunks(name TEXT, start INTEGER, bytes BLOB, PRIMARY KEY (name, start))`
  - `rig_memory_files(name TEXT PRIMARY KEY, bytes BLOB)`
- 实现 `AsyncStore`（`src/memory.rs:141` 起）：
  - 日志写入在 `IMMEDIATE` 事务里查当前长度并写入，长度不符返回 `Changed`，防并发丢更新；
  - `read_log_async` 在一个读事务里合并 chunks；
  - 每个 append 只写新增字节的 chunk。
- 依赖：`rusqlite 0.32`（`bundled`）、`tokio-rusqlite 0.6`（`bundled`）、`sqlite-vec 0.1`、`serde`、`serde_json`、`thiserror`；构建需要 C 编译器（nix devShell 有 gcc）。
- 示例：`examples/session_store_sqlite.rs`，`load_async`/`save_async` 直接跑在 `SqliteSessionStore` 上。
- 注意：它存的是日志 chunks（JSONL 记录），不是每条消息一行；要按消息/SQL 查询或全文搜索，仍需解析日志或自己另建索引；并发正确性交给 store。

### rig-postgres 0.46.0（MIT）

- 同样 `memory = ["dep:rig-memory"]`，`src/memory.rs` 提供 `PostgresSessionStore`（`impl AsyncStore`，`src/lib.rs:30` 导出）。

### rig-sqlite 的另一主业：SQLite 向量库

`rig-sqlite` 首先是一个 SQLite 向量存储（README：“implements a Rig vector store based on SQLite”），`memory` feature 只是附带能力：

- `SqliteVectorStore<T>` 与 `SqliteVectorIndex<T>` 实现 `rig_core::vector_store::{InsertDocuments, VectorStoreIndex}`，配合 `Embed` 与 embedding 模型做 RAG / 语义检索。
- 底层用 `sqlite-vec` 的 `vec0` 虚拟表，需要先注册 `sqlite3_auto_extension(sqlite3_vec_init)`；支持 `Cosine`（默认）、`L2`、`L1` 距离度量（`SqliteDistanceMetric`）。
- 文档表结构自定义：实现 `SqliteVectorStoreTable`（表名、`Column` schema、id、列值）；列支持普通 SQL 类型与 `JSON` 元数据；`Column::indexed()` 可把标量列推进 vec0 元数据过滤；crate 自动建文档表、`*_embeddings` 虚拟表与 `*_embedding_map` 映射表。
- 过滤：`SqliteSearchFilter` 支持比较、`AND/OR/NOT`、`between`、`is_null`/`is_not_null`、`LIKE`、`GLOB`，也支持 JSON 提取表达式（`metadata->>'$.source'`）；不能下推到 vec0 的过滤在后置过滤时用穷举候选保证准确。
- 细节：`sqlite-vec` KNN 的 `k` 上限 4096，超出或需精确结果时回退到全表 `vec_distance_*` 穷举扫描；一个文档可有多条 embedding，结果按文档去重取最佳；重插同一 id 会清理旧向量；支持事务批量写入 `add_rows_with_txn`。
- 依赖：`rusqlite 0.32 bundled`、`tokio-rusqlite 0.6`、`sqlite-vec 0.1`；即使只开 `memory` feature，这些依赖仍会编译（但运行时 session store 不需要初始化 `sqlite-vec` 扩展）。
- 与 khala 检索的关系：如果只想按问题/关键词检索（FTS5）不需要它；如果要语义检索，这是一个现成的 SQLite 向量后端，但需要 embedding 模型与 `sqlite-vec` 扩展。

## 4. 与当前 core 的关系

源码：`crates/core/src/context.rs`、`src/store/mod.rs`、`src/store/file.rs`。

- 当前 `Context<S: TextStore>` 的抽象是“像 String 的文本存储”：`as_str(&self) -> &str`、`len`、`push_str`、`truncate`、`clear`、`flush`。消息列表常驻内存，底层保存 JSONL 文本（每条消息一行）；`FileStore` 每 100ms 合并落盘，`MemoryStore` 在内存。
- 要实现数据库版 `TextStore` 是可行的：建一张会话表（或复用现有 SQLite 库的表），`from_store`/`as_str` 时把整段文本读入内存，`push_str` 追加、`truncate` 重写、`flush` 提交；不用改 `Inference` 与 `Context`。但这是**整段文本存库**，受 `as_str() -> &str` 约束，不能按消息做 SQL 查询/行级增量，内存占用与重写成本同文件版一样。
- 若要真正的数据库会话存储（增量日志、并发安全、跨重启恢复、压缩/裁剪、按会话名读写），优先复用 `rig-memory`：
  - 直接用 `rig-memory + rig-sqlite`（`SqliteSessionStore` + `load_async`/`save_async`）；
  - 或者自己实现 `Store`/`AsyncStore`（如接 MySQL、复用 khala 的 SQLite 库），用 `conformance::check_store` 验证；
  - 若要按消息查询/全文检索，在日志之上另建派生索引（类似 khala 的 FTS5 索引思路），不要把内部 `rig_memory_*` 表当稳定 API。
- 版本注意：`rig-memory`/`rig-sqlite`/`rig-postgres` 都按 rig 版本发布，当前工程 `rig-core 0.46.0` 对应 `0.46.0` 一套；若未来升级 rig 0.47/0.48 需同步换版本。当前 `Cargo.lock` 里没有这些 crate，本次未编译验证。

## 5. 建议

1. **若要给 core / infer 的会话加数据库后端**：优先选 `rig-memory + rig-sqlite`，复用官方日志格式、并发校验、脱敏、压缩与 conformance；`Context` 可保留为运行时唯一状态，或在会话边界用 `Conversation` + `load_async`/`save_async` 持久化。
2. **若数据库 schema 必须与其他服务共库或走 MySQL**：实现 `rig_memory::AsyncStore`（或 `Store`），不要自造会话格式与并发协议；用 `check_store` 做契约测试。
3. **若只是想把现有 JSONL 文本放进 SQLite**：实现 `TextStore` 最小，但要接受“整段文本”模型与无法按消息查询的代价。
4. **若目标是上下文可检索**：会话存储（rig-memory）与检索索引分开；索引可作为可重建派生层（FTS/向量），权威会话仍在 store 的日志里。

## 6. 会话历史能否直接向量检索

不能自动。核对 `rig-memory 0.46.0` 源码：里面没有任何 `vector` / `embedding` / `search` 代码；`SqliteSessionStore` 只把会话日志按长度与 chunks 存进 `rig_memory_logs`、`rig_memory_log_chunks`、`rig_memory_files` 三张表，不生成向量。`SqliteVectorStore` 是同一 crate 里另一项独立能力（`vec0` 虚拟表 + embedding 模型），两者可共用同一个 SQLite 连接/文件，但不会自动把会话历史喂进向量库。

要实现对会话历史的向量检索，需要自己加一层同步/索引逻辑：

1. **抽取消息**：`load_async(&store, session)` 得到 `Conversation`，或 `history()` 读 `ChangeRecord`；按消息或固定 token 切块，抽取用户/助手文本（可含工具结果，视需求）。
2. **写向量库**：用 rig-core 的 embedding 模型算向量，插入 `SqliteVectorStore<T>` 的文档表；元数据/索引列放 `session_id`、`message_id`、`role`、时间、模型等，搜索时用 `SqliteSearchFilter` 按会话/角色过滤。需要先注册 `sqlite-vec` 扩展（session store 本身不需要）。
3. **增量与变更**：会话日志是 append-only 的 `ChangeRecord`（push/splice/reset 等）。记录已索引到的 `Stamp.n/seq` 或消息 id/made，避免每次重新 embedding；遇到 splice、替换、reset 要更新或删除对应向量；会话压缩生成 summary 时决定索引原始消息还是 summary；换 embedding 模型要重建整个索引。
4. **边界**：向量检索只做语义召回，仍要按 `message_id`/`session_id` 回数据库取原文；与按消息精确读、全文 FTS 是互补能力。向量索引是可重建派生数据，不应替代 `rig-memory` 的会话日志。
