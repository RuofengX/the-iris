# skill 组件契约参考

> 性质：技术与接口契约参考（非 PRD）。产品需求、行为规则与验收标准以 `docs/prd/skill.md` 为准；本文件承接原 PRD 中的接口、配置、协议与实现约束细节，供设计与实现参考。与代码现状冲突处以代码及最新审计为准。
>
> 适用范围：`crates/skill`。技能（`SKILL.md`）扫描索引、读取、校验、写入与删除服务。
> **默认只读安全契约已在本轮代码与测试中统一**：默认四个技能根全部 `writable: false`。

## 1. 定位与不变量

1. **索引库只存元数据，正文永远以磁盘为准**：`skill.db` 不存 `SKILL.md` 正文本体；读取时通过 `core::dir_ops` 打开原目录文件读取。`frontmatter`/`raw_frontmatter`/`digest`/`size` 属于索引元数据。
2. **默认根全部只读**：内置 `agents`、`claude`、`pi`、`codex` 四个根默认 `writable: false`；只有调用方在 `roots` 中显式配置 `writable: true` 的根才允许写/删。
3. **工具面裁剪必须在服务端执行**：面外的工具不仅不出现在 `tools/list`，直接 `call_tool` 也返回工具错误（`unknown_tool`），不能只在 schema 隐藏。
4. **乐观并发防覆盖**：写 `SKILL.md` 和删技能必须带 `expected_digest`（当前内容 SHA-256）；不匹配返回 `digest_mismatch`（附 expected 与 actual），绝不盲目覆盖。
5. **路径与符号链接硬边界**：文件系统操作走目录 FD + `openat2`/`RESOLVE_BENEATH`/`dir_ops`，禁止 `..`、绝对路径与 symlink 逃逸。

## 2. `Library` 与索引刷新契约

- `Library::open(config: Config) -> Result<Self, ToolError>`：自动 `create_dir_all(db.parent())`、打开 SQLite、初始化 schema；**打开时不自动扫描**。`Library::open_in_memory()` 供测试。
- `scan_all()`：持写锁全量扫描并**整体替换**索引，返回 `ScanSummary { skill_count, diagnostics }`。
- `ensure_fresh`（工具调用前自动 freshness 检查）：按根配置一致性、目录 mtime、`SKILL.md` size+mtime、已索引支持文件 mtime、子目录 mtime 判断是否单技能重扫；技能目录已消失则从索引删除。**与 `cache_ttl_ms` 无关**。
- `cache_ttl_ms`（默认 5000ms）**只是 MCP 响应里给客户端的 `with_ttl_ms` 缓存提示**，不是服务端刷新间隔。
- 扫描去重与 symlink 规则：跨根按 `(dev, inode)` 去重（配置顺序决定根优先级）；根级 symlink 只允许解析到已配置根的规范路径集合内（否则诊断 `symlink_outside_roots`）；技能目录内 symlink 必须 `RESOLVE_BENEATH`（否则 `symlink_escape`）。

## 3. 配置与默认根契约

`skill::Config`（`SkillError`/`ConfigError`）关键项：
- `db`（默认 `~/.agents/skill.db`，环境变量 `IRIS_SKILL__DB`）、`socket`（默认 `~/.agents/skill.sock`，写/危险端点分别追加 `.write` / `.dangerous`）。
- `roots`：`Root { alias, path, writable, include_hidden }`（`alias` 不允许重复或非法字符）。环境变量 `IRIS_SKILL__ROOTS` 为 JSON 数组，可覆盖默认根并显式开启某个根的 `writable: true`。
- 开关约束：`read_only` 与 `dangerous` **互斥**（同时 true 报配置错误）；独立进程只在 `!read_only` 时绑定写端点，只在 `dangerous` 时绑定 dangerous 端点。
- `include_nested`（默认 `false`）、`page_size`（默认 50）。

**默认四根表（全部为只读）**：

| alias | 路径 | 默认 writable | 默认 include_hidden |
| --- | --- | --- | --- |
| `agents` | `~/.agents/skills` | `false` | `false` |
| `claude` | `~/.claude/skills` | `false` | `false` |
| `pi` | `~/.pi/agent/skills` | `false` | `false` |
| `codex` | `~/.codex/skills` | `false` | `true` |

在默认全只读配置下调用写/删工具返回 `read_only_root`（`skill_create` 在没有任何可写根时返回 `read_only`「没有配置可写根」）。工具描述已同步写明「需通过 roots 显式配置 writable=true」，不再声称默认 `~/.agents/skills` 可写。

## 4. 传输、路由与鉴权契约

```rust
pub fn mcp_router<H>(handler: H, auth: Option<Arc<EndpointToken>>) -> axum::Router // 唯一路由 /mcp
pub async fn serve_mcp_tcp<H>(listener: TcpListener, handler: H, auth: Option<Arc<EndpointToken>>) -> Result<(), DaemonError>
pub async fn serve_unix<H>(listener: UnixListener, handler: H) -> Result<(), DaemonError>
```

- `mcp_router` / `serve_mcp_tcp`：`auth = Some(EndpointToken)` 时校验 `Authorization: Bearer`，常量时间比较，失败 `401` + `WWW-Authenticate: Bearer`。
- `serve_unix`（独立 UDS）：**不接受 auth 参数**，固定 `mcp_router(handler, None)`，安全边界完全靠套接字权限 `0660` 与系统用户隔离。
- 独立守护进程默认三个端点（读、`.write` 写、`.dangerous` 危险）走 UDS；可配置对外 TCP。
- 桌面 `app` 嵌入：`host.rs` 目前挂**单一 `/skill/mcp`**，使用 `ToolSurface::Dangerous` 面 + Bearer token（宿主内存 `skill_token`）；宿主 `config` 虽设 `dangerous: true`、`read_only: false`，但默认 `roots` 仍全部 `writable: false`，所以 4 个写/删工具在列表中可见、实际调用会返回 `read_only` / `read_only_root`。写/删安全同时受宿主策略集约束：当前代码 `policy.rs` 的 `standard` 与 `strict` 已通过 `UPSTREAM_WRITE_TOOLS` 把 `skill_create`/`skill_write`/`skill_write_file`/`skill_delete` 四个工具设为 **`ask`**（修正本节旧版「默认 standard 不弹审批」的过时说法）。

## 5. 工具面与工具契约

枚举名 **`ToolSurface`**：`Read`（4）、`Write`（7 = 4+3）、`Dangerous`（8 = 7+1，再加 `skill_delete`）。`SkillHandler::new` 默认是 `Dangerous` 面；限制面必须用 `SkillHandler::with_surface`。

错误返回形态：业务/工具错误作为 MCP 工具结果里的 **`ToolError` JSON**（含错误码与字段）返回（`unknown_tool` / `invalid_arguments` / `read_only_root` / `read_only` / `digest_mismatch` 等），不走 JSON-RPC 协议级错误；成功写操作会发送 `resources/list_changed` 通知。

### 5.1 `Read`（4 个）

| 工具 | 参数（* 必填） | 返回与行为 |
| --- | --- | --- |
| `skills_list` | `query?`、`source?`、`nested?` | `{count, skills}`；每项 name/description/uri/source/nested；`disable-model-invocation` 的技能不返回 |
| `skill_load` | `uri?`、`name?` | 正文（去掉 frontmatter）、frontmatter、digest、size、支持文件列表（不含支持文件正文）、diagnostics；重名返回候选列表要求改用 `uri` |
| `skill_read` | `uri*`、`path*` | 相对技能目录路径；拒 `..`/绝对路径/symlink；utf8 文本或 base64 二进制；返回 uri/path/size/digest/mime_type/encoding/content |
| `skill_validate` | `uri?`、`name?` | 指定技能返回 `{ok,name,uri,source,diagnostics}`；都不给返回全局诊断与问题技能汇总 |

### 5.2 `Write` 增量（3 个）

| 工具 | 参数 | 契约规则 |
| --- | --- | --- |
| `skill_create` | `name*`、`description*`、`body?`、`source?`、`frontmatter?`、额外顶层 frontmatter 字段（flatten） | 在显式 `writable=true` 的根创建目录和 `SKILL.md`；`name` 须小写字母/数字/连字符、长度 1–64；写后触发扫描失效与通知 |
| `skill_write` | `uri?`/`name?`、`content?`、`body?`、`frontmatter_patch?`（值为 null 表示删键）、**`expected_digest*`** | `content` 不能与 `body`/`frontmatter_patch` 同给；三者至少给其一；`expected_digest` 不匹配报 `digest_mismatch`；原子替换；不支持改名 |
| `skill_write_file` | `uri?`/`name?`、`path*`、`content*`、`encoding?`（`utf8` 默认 / `base64`）、`expected_digest?` | 自动建父目录；临时文件 + rename 原子替换；**不能写 `SKILL.md`**（改正文请用 `skill_write`）；拒 `..`/绝对路径/symlink/特殊文件 |

### 5.3 `Dangerous` 增量（1 个）

- `skill_delete`：`uri?`/`name?`、**`expected_digest*`**。只删可写根中的技能目录并级联清理嵌套子技能与文件索引；拒绝只读根与 symlink 技能目录；仍有活跃 exec/引用的检查在文件层执行；删除不可恢复。

### 5.4 SEP-2640 MCP 原语扩展

除工具外还支持：`list_skills`、`get_skill`、`list_resources`、`read_resource`、`read_resource_directory`。分页 `page_size`（默认 50），游标为偏移量字符串：非数字游标返回 JSON-RPC `-32602`，游标越过末尾返回空页 + 空游标（不报错）。

## 6. 多会话与对端协作边界（目标契约）

1. **`/skill/mcp` 只在本地回环监听器的 `/skill` 前缀下提供**，用内存 `skill_token` 鉴权；对端 HTTPS 监听器**绝不**直接挂载 `/skill` 或 `/skill/mcp`（外部直接访问返回 404）。
2. **对端会话默认不授予任何 `skill` 工具**：远端对端通过 A2A 调本机共享卡时，其模型上下文跑在本机 infer 上，工具来自服务端注入的对端会话 MCP 作用域。该作用域默认 `tool_policy = {"*":"off"}`，不包含 `skills_list`/`skill_load` 等任何技能库工具（避免把主人的私有技能库内容与目录结构默认暴露给对端）；只有主人在该 peer 的 `tool_policy` 中把**精确工具全名**（如 `skill_load`）显式设为 `allow`/`ask` 时，才挂载对应工具（`tool_policy` 不做前缀通配匹配）。
3. **技能写工具的 `ask` 审批归属**：对端会话若被显式授予 skill 写/删工具，其 `ask` 审批作为工具卡直接出现在该对端会话自己的消息流中（`origin="peer"` 会话归入会话列表「对端会话」分组），在会话内用 `Confirmation` 批准或拒绝；「本会话始终允许」只在该 `(peer_id, contextId)` 作用域内有效，权限收紧或解绑即清。默认四根只读时即使批准也仍由 `skill` 后端按 `read_only_root` 拒绝（宿主不为对端自动开启可写技能根）。
4. **本地子代理继承技能工具**：本地 `delegate` 子代理**直接复用父会话的同一个宿主 MCP 作用域**（`ScopeRegistry` 中该会话 MCP 标 `inheritable=true` 时），因此子代理看到的 `skill` 工具集与父会话完全相同（不多也不少）；对端发起的本地子代理因为父作用域本身就受该对端 `tool_policy` 约束，子代理自然也不会多拿到主人的技能权限。

## 7. 索引库表结构与验收

`skill.db` 表：`roots`、`skills`（uri/name/description/frontmatter/raw_frontmatter/digest/size/mtime/诊断等元数据，**无正文字段**）、`skill_files`、`skill_dirs`、`diagnostics`。

验收方式：
1. `config` 单测锁定「默认四个根全部只读」，环境变量显式 `writable:true` 的单测锁定覆盖生效。
2. 面裁剪与工具数量测试：`Read`/`Write`/`Dangerous` 分别暴露精确 4/7/8 工具（`daemon/mcp.rs` 测试已断言）。
3. 并发写测试：多客户端同时写同一技能且同一 `expected_digest` 时只允许一个成功，其余收到 `digest_mismatch`（已有 `tests/integration.rs` 覆盖）。
4. 路径安全测试：`..`、绝对路径、逃逸 symlink 均被拒（已有集成测试覆盖）。
5. 协作边界验收（目标）：对端 HTTPS 端口访问 `/skill/mcp` 返回 404；默认对端会话的 MCP `tools/list` 不含任何 skill 工具（`skills_list`/`skill_load` 也不在）；显式给对端 `skill_load` 精确权限后 `skill_write` 仍不可见，被授予写工具且 `ask` 时审批只出现在该对端的审批待办中。
