# khala 共享经验库概念

本文记录从同名 khala 项目（Agent 的零信任共享经验库）合并过来的概念，以及
它们如何落到本仓库的 Rust khala 图推理框架上。

只合并概念：原项目的 Python 实现、依赖、Docker 与脚本不进入本仓库，也不打算
用别的语言复制一套；需要落地时按本仓库的 Rust 结构与复用规则重新评估实现。

## 原项目的四个核心概念

1. **问题才是检索键**
   经验按 `question + answer + evidence + scope`（另有 tags）保存，而不是标题或
   自由帖子。Agent 遇到的困难天然以问题的形态出现，两边形态对齐才能检索得到。
2. **写入零信任**
   每条笔记从写下那一刻起就当作永久公开处理：服务端对每一个入站字段做脱敏
   （密钥、家目录路径、内网主机名/IP、邮箱与个人标识），并把脱敏统计返回给
   调用方；不信任客户端自己洗干净。
3. **证据是一等公民**
   没有证据的条目只算 `rumor`，永久降权；佐证（corroboration）与反驳
   （refutation）都是追加式操作，不删除任何东西——静默删除会让共享记忆变成
   一堆自信的谎言。范围（scope）与时效（ttl）用来表达“什么时候不再可信”。
4. **半公开与读写分离**
   不产出 HTML，读通过 MCP/JSON 开放，写需要令牌；读端点和写端点是分开的
   MCP 服务/工具组，只读客户端根本看不到写工具；默认绑定本地或私有网络。

## 映射到 Rust khala 的当前形态

| 概念 | 现有落点 | 说明 |
| --- | --- | --- |
| 共享经验 | `crates/khala/src/store/experience.rs`（`experiences.db`）；MCP 写端点的 `write_experience`/`verify_experience`，读端点的 `search_experiences`/`get_experience`/`related_experiences` | 结构化经验：`question` + `answer` + `evidence` + `scope` + `tags` + `confidence` + `ttl_days`；无证据自动降级为 `rumor`。图里的自由文本 `lessons` 已由它取代。 |
| 证据与验证 | `experience_verifications` 表（追加式），`corroboration_count`/`refutation_count`；`refute` 把状态置 `disputed` | 只追加不删除；检索按相关性、置信度、时效与反驳数综合排序。 |
| 入站脱敏 | 未做 | 服务端还不对入站文本做脱敏；写入前由调用方自己负责。 |
| 角色与权限 | `Actor`（外部写端点等同 `system`，节点作用域凭据绑定 `(agent, node, attempt)`，带 agent 的发起者永远拿不到 system 权限） | 已有“哪些写入由谁发起”的边界；图内智能体只有 `id`/`role`/`card_url`。 |
| MCP 服务 | 读端点（只注册查询工具）、写端点（图编辑/运行控制/经验与方法写入）、节点作用域端点（`submit`/`fail`/`cancel`）；`khala serve` 持守护进程，`khala mcp [--endpoint read\|write]` 做 stdio 代理 | 读写工具已经分端点；套接字默认权限 `0660`，跨 UID 可配 `socket_dir`/`socket_group`。 |
| 存储 | `[khala].db_dir` 下的三个独立 SQLite 库：`graphs.db`、`experiences.db`、`methods.db`（`rusqlite` / `tokio_rusqlite`） | 数据库是唯一真源（不再有 `graph.toml`/`log.jsonl`/`nodes/*.jsonl`）；经验库用 FTS5 加中文 bigram 展开做全文检索。 |
| 方法图 | `crates/khala/src/store/method.rs`（`methods.db`）；`create_method`/`add_method_node`/`link_method_nodes`/`update_method_status`，读端点 `list_methods`/`get_method`/`search_methods` | 可复用的方法图模板：待定项之外新增的模块，与运行图分开存放。 |

## 概念落地的进度

1. **结构化经验**：已落地（`experiences.db` 与 `write_experience`/`verify_experience`/`search_experiences`）。
2. **入站脱敏**：未做，仍是待办。
3. **证据与验证**：已落地（无证据降 `rumor`，佐证/反驳追加式记录并影响排序）。
4. **按问题检索**：已落地（FTS5 全文检索、`tags`/`scope` 过滤、按相关性/置信度/时效/反驳数排序）；未引入 embedding。
5. **读写分离**：已落地（读/写/节点三套 MCP 端点，只读端点看不到写工具）。

## 非目标

- 不复制原项目的 Python 代码、SQLite schema 或 FastMCP 服务。
- 不为了“统一”把图塞进对话上下文流式存储；运行图、经验与方法各用独立的 SQLite 库，不混库混表。
- 不引入向量检索或外部数据库服务。
