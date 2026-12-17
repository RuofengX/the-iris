# skill：the-iris 技能库 MCP 服务端

独立的技能库服务端二进制：聚合多个传统 skills 目录（`SKILL.md`），底层用 SQLite 只存索引与元数据，正文与支持文件始终直接读磁盘原文件（零拷贝），通过 MCP 同时暴露 SEP-2640 技能扩展与兼容性工具面。

```text
MCP 客户端 --Streamable HTTP over Unix 套接字--> skill serve（SQLite 索引 + 多根扫描）
```

## 为什么不直接复用 `rmcp::SkillCatalog`

项目硬规则要求先找现成实现。评估过的现成方案：

| 方案 | 结论 |
| --- | --- |
| `rmcp::SkillCatalog`（`skills-fs` 特性） | 单根；跳过所有 `.` 开头条目（丢 `~/.codex/skills/.system`）；不跟随 symlink（丢 `~/.pi/agent/skills` 下 12 个 symlink）；512 文件 / 16 MiB 直接跳过（会跳过 `design-taste-frontend`、`impeccable`、`police-skills`）；全量文件字节快照进内存；只读、无写回、无刷新策略；嵌套技能全部单独列出会撑爆列表。无法满足多根零拷贝、可写根与渐进披露要求。 |
| 每根一个 `SkillCatalog` | URI 默认是 `skill://<path>/SKILL.md`，多根同名/路径冲突；上述限制仍然存在。 |
| symlink farm 汇总目录 | 真实语料本身已有大量 symlink 与断链，写回目标混乱且易成环。 |
| 导入/复制到库自有目录 | 破坏零拷贝，与 `npx skills`、git 管理的技能目录脱节。 |
| bind mount | 需要系统权限，不适合普通用户进程。 |

因此只自研「多根目录聚合服务」这一层；其余全部复用上游：

- 协议、类型与校验：`rmcp` 的 `ServerHandler`、`StreamableHttpService`、`StreamableHttpServerConfig`、`LocalSessionManager`、`Skill`、`SkillFrontmatter`、`SkillResource`、`SkillResources`、`Skill::validate`、`ListSkillsResult`、`GetSkillResult`、`notify_resource_list_changed`。
- YAML：`yaml_serde` 0.10（与 rmcp 的 `skills-fs` 使用同一解析器）。
- SQLite：workspace 的 `rusqlite`（0.32 bundled）与 `tokio-rusqlite` 0.6，不引入第二套 SQLite 链接。
- 其余：`base64`、`mime_guess`、`percent-encoding`、`sha2`、`clap`、`figment`、`serde`/`serde_json`、`thiserror`。

`skill` 的 `Cargo.toml` 启用了 `rmcp` 的 `server`、`transport-streamable-http-server` 特性（workspace 已有 `client` 等特性），没有启用 `skills-fs`。

## CLI 用法

```sh
# 常驻守护进程：按配置绑定读/写/dangerous 端点（权限固定 0660，可配置目录）；
# 每个端点都在 /mcp 上提供 Streamable HTTP MCP；
# Ctrl-C / SIGTERM 优雅退出并删除套接字
skill serve
```

客户端用 `http://localhost/mcp` 作 URL、通过对应端点的 Unix 域套接字连接（例如
`core::tool::mcp::McpConfig` 的 `url` + `socket`）。

配置只从 `IRIS_SKILL__*` 环境变量读（见下方「配置」与 `docs/design/config.md`）：没有配置文件、没有 `--config`，也不生成默认配置。

### 端点与工具面

工具按端点分成三个工具面，默认绑定读端点与写端点（dangerous 端点默认关闭）：

| 端点 | 套接字 | 注册的工具 |
| --- | --- | --- |
| 读（默认绑定） | `IRIS_SKILL__SOCKET` | `skills_list`、`skill_load`、`skill_read`、`skill_validate` |
| 写（默认绑定） | `<socket>.write` | 读工具加 `skill_create`、`skill_write`、`skill_write_file` |
| dangerous（默认不绑定） | `<socket>.dangerous` | 读/写工具加 `skill_delete`（需 `IRIS_SKILL__DANGEROUS=true`） |

- 读端点套接字只给读工具面；客户端要写工具就显式连 `<socket>.write`，要删技能
  就连 `<socket>.dangerous`。
- `skill_delete` 不在读/写工具面里，只在 dangerous 端点（且 `IRIS_SKILL__DANGEROUS=true` 时才会绑定该端点）。
- `IRIS_SKILL__READ_ONLY=true` 时守护进程只绑定读端点、只注册读工具，写/dangerous 端点都不存在。
- 套接字权限（默认 0660）与所属组是真正的接入控制；端点分离只是把模型能看到的工具面降到所需最小集。

## 配置（环境变量）

只从 `IRIS_SKILL__*` 环境变量读，标量按 `__` 分层；没有配置文件、没有 `--config`，
也不生成默认配置。没设的变量用默认值，不认识的变量忽略。变量表（详见
`docs/design/config.md`）：

| 变量 | 含义 | 默认 |
| --- | --- | --- |
| `IRIS_SKILL__SOCKET` | 读端点套接字；写端点是它加 `.write`，dangerous 端点是加 `.dangerous` | `~/.agents/skill.sock` |
| `IRIS_SKILL__SOCKET_DIR` | 非空时只替换套接字目录、保留原文件名 | 空 |
| `IRIS_SKILL__DB` | SQLite 索引库 | `~/.agents/skill.db` |
| `IRIS_SKILL__ROOTS` | 扫描根，JSON 数组（见下） | 内置常见根 |
| `IRIS_SKILL__INCLUDE_NESTED` | 默认是否列出嵌套技能 | `false` |
| `IRIS_SKILL__CACHE_TTL_MS` | 列表/读取结果的缓存提示（毫秒） | `5000` |
| `IRIS_SKILL__PAGE_SIZE` | 列表与目录分页的每页条数 | `50` |
| `IRIS_SKILL__READ_ONLY` | 只读模式：只绑定读端点、只注册读工具 | `false` |
| `IRIS_SKILL__DANGEROUS` | 开放 dangerous 端点（`skill_delete` 所在端点） | `false` |

`IRIS_SKILL__ROOTS` 是一个 JSON 数组，每项是 `alias`、`path`，可选 `writable`（默认
`false`）与 `include_hidden`（默认 `false`）：

```sh
IRIS_SKILL__ROOTS='[
  {"alias":"agents","path":"~/.agents/skills","writable":true},
  {"alias":"claude","path":"~/.claude/skills"},
  {"alias":"pi","path":"~/.pi/agent/skills"},
  {"alias":"codex","path":"~/.codex/skills","include_hidden":true}
]' skill serve
```

没设 `IRIS_SKILL__ROOTS` 时用内置的四个常见根，内容与上面等价（`codex` 根
`include_hidden: true`，从而导入 `.codex/skills/.system` 下的技能）。

- 路径开头的 `~` / `~/` 按 `HOME` 展开（不支持 `~user`）；相对路径相对进程当前目录解析。
- 不存在的根目录不会导致启动失败：跳过并记录 `root_missing` 诊断，stderr 也会打印 warning。
- `alias` 只能包含 ASCII 字母数字与 `-_.`，不能以 `-` 开头，且不能重复；alias 是 URI 命名空间。
- 默认只有 `agents` 可写；其余根只读。把某根设为 `writable: true` 才会允许写工具写入。
- `IRIS_SKILL__READ_ONLY=true` 与 `IRIS_SKILL__DANGEROUS=true` 不能同时开；`DANGEROUS` 默认 `false`（不绑定 dangerous 端点）。
- 默认未自动扫描 `<cwd>/.agents/skills` 等项目根；需要时在 `IRIS_SKILL__ROOTS` 里追加只读或可写根（是否做项目自动发现与信任门留待产品确认）。

## 扫描、聚合与渐进披露规则

### 目录发现

- 一个目录包含普通文件 `SKILL.md` 即被识别为一个技能。根目录自身的 `SKILL.md` 不作为技能（给 `root_skill_md_ignored` 诊断）。
- 默认只列顶层技能：已位于某个技能目录内部（祖先目录有 `SKILL.md`）的技能记为 `nested = true`，不出现在默认列表里；仍会被索引，可通过 `skills_list(nested=true)`、`IRIS_SKILL__INCLUDE_NESTED=true` 或显式 uri 按需访问。父技能的文件清单仍包含其嵌套子树文件（与 SEP-2640 一致）。
- 隐藏目录：`.git`、`node_modules` 始终跳过；其他 `.` 开头条目默认跳过，根的 `include_hidden: true` 时扫描（默认 `codex` 根打开，从而导入 `.codex/skills/.system` 下的技能）。
- 跟随 symlink：根下的 symlink 目录会被解析到规范真实路径，并记录规范路径到 SQLite；断链记为 `dangling_symlink` 后跳过。根级 symlink（不在任何技能目录内部）解析后的真实路径必须落在**所有已配置根的 canonical 路径集合**内（真实语料里 `~/.pi/agent/skills` 的 symlink 指向另一个已配置根，照旧跟随），指向根外（例如 `/`）的 symlink 记 `symlink_outside_roots` 后跳过、不跟随，其下技能不会进入索引、列表与 MCP 表面。技能目录内部的 symlink 用 `RESOLVE_BENEATH` 限定在该技能目录里，解析后必须仍位于该技能目录内，否则记 `symlink_escape` 后跳过、不跟随；目录环用已访问的 `(设备号, inode)` 防止死循环。
- 扫描全程从根 FD 出发（`core::safe_fs`，`openat2`）：目录列举、`SKILL.md` 与支持文件读取、摘要计算都作用在已打开的 FD 上，不在检查后按路径重开，扫描期间的 symlink 替换不会把技能外内容带进清单。
- 非 UTF-8 名称、特殊文件（FIFO/设备等）跳过并记诊断；不设文件数、字节数或扫描深度上限，全量扫描。

### 去重与重名

- 同一真实目录（规范路径相同）被多根或 symlink 指向时只保留一个。优先级排序键：可写根优先、非嵌套优先、配置顺序、根内相对目录路径。被淘汰来源记 `duplicate_skill`（info）诊断；保留项的 `source` 是获胜根别名。
- 不同真实目录但技能名相同：**全部保留**（URI 含根别名，互不冲突），列表同时展示并用 `source` 区分；按 `name` 调用 `skill_load` 或写工具时返回 `ambiguous_name` 与候选列表（含 uri/source），需改用 `uri`。全局诊断中有 `duplicate_name` 警告。
- 极少数目录名与名字不一致可能撞 URI：只保留优先级高者并记 `duplicate_uri`。

### 宽松 frontmatter 与诊断

- YAML 解析失败、缺少 frontmatter/结束分隔符、非映射、缺 `name`/`description`、类型不符都只记诊断，不阻断读取：`name` 缺失时用目录名，`description` 缺失时空串。
- `name` 不合规时自动规范化成可用名字并记 `invalid_name`；是否合法直接复用 `rmcp::model::Skill::validate`（含 NFKC 与 Unicode 类别规则），避免与上游分歧。URI 最后一段始终等于对外提供的技能名。
- 超长 description（>1024）、列表型 `allowed-tools`/`compatibility`、`metadata` 非字符串值、`name` 与目录名不一致等记为 warning，值按宽松方式保留。
- 额外扩展字段原样保留在 frontmatter 中；原始 frontmatter 内部文本（`raw_frontmatter`）存入 SQLite，用于写回时保留原有排版与注释。
- `disable-model-invocation: true`（或 `disable_model_invocation`、字符串 `"true"`）的技能从 `skills_list` 与 SEP-2640 `skills/list`、`resources/list` 中隐藏（仍可按 uri 直接加载用于诊断）。
- 诊断码：
  - 根与目录/文件扫描：`root_missing`、`root_unreadable`、`root_not_dir`、`root_skill_md_ignored`、`unreadable_skill_md`、`unreadable_directory`、`unreadable_entry`、`unreadable_file`、`non_utf8_name`、`unsupported_file`、`dangling_symlink`、`symlink_escape`、`symlink_outside_roots`、`symlink_cycle`、`duplicate_directory`、`duplicate_skill`、`duplicate_name`、`duplicate_uri`。
  - frontmatter 解析与规范：`skill_md_not_utf8`、`missing_frontmatter`、`unclosed_frontmatter`、`invalid_frontmatter`、`frontmatter_not_mapping`、`missing_name`、`invalid_name`、`name_mismatch`、`missing_description`、`invalid_description`、`description_too_long`、`allowed_tools_not_string`、`compatibility_too_long`、`compatibility_not_string`、`metadata_non_string_values`、`metadata_not_mapping`。

## URI 约定

- 技能：`skill://<root-alias>/<name>/SKILL.md`；嵌套技能为 `skill://<root-alias>/<父路径...>/<name>/SKILL.md`。
- 若技能目录名与技能名不一致，URI 在目录路径后追加 `<name>`，保证最后一段仍等于技能名且不会与兄弟目录撞名（例如 `skill://alias/foo/bar/SKILL.md`）。
- 支持文件：在技能基础 URI 后接相对路径，路径段按 RFC 3986 百分号编码（保留字母数字与 `-._~`）。
- `.system` 等隐藏容器目录出现在 URI 路径中（如 `skill://codex/.system/imagegen/SKILL.md`）。

## SQLite 索引存什么

- `roots`：根配置与根目录 mtime、规范路径、优先级。
- `skills`：根别名/顺序/优先级、相对目录、规范真实路径、URI、name/description、frontmatter（JSON）、原始 frontmatter 文本、`SKILL.md` 摘要/大小/mtime、技能目录 mtime、嵌套/禁用标志、诊断。
- `skill_files`：文件清单（相对路径、大小、mtime、`sha256:` 摘要），含 `SKILL.md`。
- `diagnostics`：全局扫描诊断。
- **不存 `SKILL.md` 正文**，也不存支持文件内容；读取正文/文件时直接打开磁盘原文件（零拷贝）。数据库默认在 `~/.agents/skill.db`，可配置。

### 索引何时刷新

- 启动 `skill serve` 时执行一次全量扫描导入。
- 写工具成功后只重扫受影响的技能目录并更新索引，同时尽力发送 `notifications/resources/list_changed`（只发给当前连接；其它连接在下次请求时通过刷新检查或直接看到最新索引）。
- 每个读/写请求前做惰性 mtime 检查：
  - 根目录 mtime 变化或根配置变化 -> 全量重扫所有根（发现新增/删除的顶层技能）。
  - 单个技能目录 mtime 或 `SKILL.md` 的 size/mtime 变化 -> 只重扫该技能；`SKILL.md` 消失 -> 从索引移除。
- 没有文件监视器。未触及上述 mtime 的深层支持文件新增/修改不会立即进入 SEP-2640 清单摘要，但 `skill_read` / `resources/read` 总是读磁盘当前内容；重启服务或通过写工具写入会刷新。`SKILL.md` 内容与 `description` 等元数据在外部修改后会按上述规则刷新。

## MCP 表面

### 能力声明

`initialize` 返回 `tools`、`resources`（含 `listChanged`），以及扩展：

```json
{ "extensions": { "io.modelcontextprotocol/skills": { "directoryRead": true } } }
```

### SEP-2640 标准方法

| 方法 | 行为 |
| --- | --- |
| `skills/list` | 可见技能分页列表（默认顶层、隐藏禁用项；每页 `page_size` 条，游标为偏移量字符串）。每个 `Skill` 含 `uri`、完整 `frontmatter`、`resources` 完整文件清单（`uri`/`sha256:` digest/size），`_meta.source` 与 `_meta.nested`。 |
| `skills/get` | 按 `SKILL.md` URI 返回单个 `Skill`，未知 URI 返回 `-32602`。 |
| `resources/list` | 列出可见技能的 `SKILL.md` 资源（分页）。 |
| `resources/read` | 读取 `SKILL.md` 或技能内支持文件；文本返回 `text`，二进制返回 base64 `blob`，带 mimeType；不设字节上限，路径限制在技能目录内。 |
| `resources/directory/read` | 列技能根或子目录的直接子项（文件 + `inode/directory` 目录），支持游标分页；带 source/digest 元数据。 |

`skills/list`、`skills/get`、`resources/list`、`resources/read`、`resources/directory/read` 的结果都显式设置 `ttlMs = cache_ttl_ms` 与 `cacheScope = "private"`；按 SEP 规范与 rmcp 行为，对协商到 2026-07-28 的对端保留缓存提示，对旧协议对端由 rmcp 剥离。

分页规则（`skills/list`、`resources/list`、`resources/directory/read` 共用）：每页 `page_size` 条（`IRIS_SKILL__PAGE_SIZE`，默认 50），游标是已返回条数的偏移量字符串，`next_cursor` 为空表示没有下一页。非数字游标是 JSON-RPC 参数错误（`-32602`），越过末尾的游标返回空页（不报错）。目录读取的条目按名字排序：文件带 `size` 与 `digest` 元数据，子目录保留 `inode/directory` 且没有 `digest`；技能内的子目录用同样的游标规则再分页。

### 兼容性工具面

所有客户端（包括当前 irish 的通用 MCP 工具适配）都可用。工具集按端点裁剪（见「端点与工具面」）；工具失败返回 `CallToolResult::error` 文本（`{"error":{"code","message","details"?}}`），不抛 JSON-RPC 协议错误；成功返回简洁 JSON 文本。不在当前端点工具面里的工具当作 `unknown_tool` 拒绝。

| 工具 | 主要参数 | 返回 |
| --- | --- | --- |
| `skills_list` | 可选 `query`（name/description 子串，忽略大小写）、`source`（根别名）、`nested`（默认取配置） | `{"count","skills":[{"name","description","uri","source","nested"}]}`，只返回第 1 层元数据；隐藏禁用项 |
| `skill_load` | `uri` 或 `name` | `{"name","description","uri","source","nested","disabled","digest","size","frontmatter","body","files":[{"path","uri","size","digest"}],"diagnostics"}`；`body` 为去掉 frontmatter 的 Markdown 正文；`files` 只列支持文件不预读 |
| `skill_read` | `uri`、`path`（相对技能目录） | `{"uri","path","size","digest","mime_type","encoding":"utf8"|"base64","content"}`；拒绝 `..`/绝对路径/symlink 逃逸/特殊文件 |
| `skill_validate` | 可选 `uri`/`name`；都不给时返回全局扫描诊断与有诊断的技能汇总 | `{"ok","name","uri","source","diagnostics"}` 或 `{"ok","skill_count","diagnostics","skills_with_diagnostics"}`；`ok` 只在没有任何诊断时为 `true`（warning 也算诊断） |
| `skill_create` | `name`、`description`、可选 `body`、`source`、`frontmatter` 对象及其余顶层字段（作为额外 frontmatter 字段） | `{"created":true,"name","uri","source","digest","size"}`；只允许可写根，目标目录必须不存在 |
| `skill_write` | `uri`/`name`；`content`（完整替换）或 `body`/`frontmatter_patch` 至少之一；必填 `expected_digest` | `{"updated":true,"name","uri","source","digest","size"}`；摘要不符返回 `digest_mismatch`；不支持改名 |
| `skill_write_file` | `uri`/`name`、`path`、`content`、可选 `encoding`（`utf8` 默认或 `base64`）、可选 `expected_digest` | `{"written":true,"skill_uri","uri","path","size","digest"}`；不能写 `SKILL.md` |
| `skill_delete` | `uri`/`name`、必填 `expected_digest` | `{"deleted":true,"name","uri","source"}`；递归删除技能目录并清理索引 |

全部工具错误码（`{"error":{"code"}}`）：`already_exists`、`ambiguous_name`、`db_error`、`digest_mismatch`、`internal_error`、`invalid_arguments`、`invalid_frontmatter`、`invalid_name`、`invalid_path`、`invalid_skill_md`、`invalid_utf8`、`io_error`、`json_error`、`not_directory`、`not_found`、`not_regular_file`、`path_escape`、`read_only`、`read_only_root`、`symlink_escape`、`symlink_not_allowed`、`unknown_root`、`unknown_tool`。

## 写入安全与语义

- 只允许写 `writable: true` 的根；从根 FD 逐段打开技能目录，技能目录本身（或路径上任何一段）是 symlink 时读写工具（`skill_load`/`skill_read`/`resources/*`/写工具/`skill_delete`）都拒绝 `symlink_not_allowed`，不跟随 symlink 读取或写入；技能目录超出根范围返回 `symlink_escape`/`path_escape`。
- 路径校验逐段进行：拒绝绝对路径、Windows 盘符、`..`/`.`/空段、反斜杠、NUL、`.git`/`node_modules`；读取与写入都从可信根目录/技能目录 FD 出发用 `openat2`（`RESOLVE_BENEATH`/`NO_SYMLINKS`/`O_NOFOLLOW`）逐段打开，实际 I/O 作用在已打开的 FD 上，不在检查后按路径重开。`skill_write_file` 逐段拒绝任何已存在的 symlink，目标必须是普通文件（或不存在），拒绝目录与 FIFO/设备等特殊文件。路径长度不额外设限：超过文件系统单段上限（`NAME_MAX`，通常 255 字节）由内核拒绝，工具返回 `io_error`，不落盘。
- 原子写：同目录隐藏临时文件（`.<name>.tmp-<pid>-<纳秒时间戳>`）写入 + `sync_all` + `rename`；失败清理临时文件。
- `expected_digest`：`skill_write` 与 `skill_delete` 必填，同时校验数据库摘要与实际磁盘 `SKILL.md` 摘要（以磁盘为准）；`skill_write_file` 可选，提供时校验目标文件当前摘要（目标不存在也视为不匹配）。不匹配返回 `digest_mismatch` 与 expected/actual 细节。同一进程内的写操作由库的写锁串行化：两个并发 `skill_write` 带同一 `expected_digest` 只有一个成功，另一个返回 `digest_mismatch`（`details.actual` 是胜者写下的摘要）；原子写保证并发读永远看到某个完整版本。
- `skill_write` 的 body-only / `frontmatter_patch` 保留未改动 frontmatter 块的原始文本与注释；被 patch 的顶层键重新序列化为 YAML，`null` 表示删除该键；未改动块原样拼接。
- 写入后重新解析/扫描技能并更新 SQLite 索引，然后尝试发送 `resources/list_changed`。
- `skill_delete` 递归删除规范技能目录（FD 相对的 `core::safe_fs::remove_dir_tree_under`，从可写根目录 FD 出发逐段打开，不跟随目录内 symlink）；要求技能目录本身不是 symlink 且位于可写根内；同时删除嵌套子技能的索引。它不在读/写端点的工具列表里，只在 dangerous 端点（`IRIS_SKILL__DANGEROUS=true`）注册。
- 工具面与根可写性是两层开关：`IRIS_SKILL__READ_ONLY=true` 让守护进程只提供读端点（只注册读工具）；把可写根全部设为 `writable: false`（或删掉可写根）则即使接写端点也写不进去。

## 测试

```sh
cargo test -p skill
```

覆盖范围：

- 单元测试：配置默认值与环境变量解析（含 `READ_ONLY`/`DANGEROUS` 互斥）、宽松 frontmatter 解析/写回补丁/YAML 转义、URI 编解码与路径校验、扫描（symlink、断链、隐藏目录、嵌套、去重、symlink 文件/目录逃逸不跟随、SKILL.md symlink 逃逸被拒、根下指向已配置根的 symlink 仍跟随与重扫、根级 symlink 指向 `/` 或根外被拒并留 `symlink_outside_roots` 诊断、坏文件仅诊断）、传输层（UDS HTTP MCP 握手与多客户端、套接字权限 0660、旧套接字清理、非 `/mcp` 路径 404）。
- 集成测试：多根聚合与来源可见性、重名候选、嵌套默认隐藏与 `IRIS_SKILL__INCLUDE_NESTED`/参数开启、禁用技能隐藏、`skill_read` 文本/base64/穿越/绝对路径/symlink 逃逸、`skill_validate`（frontmatter 错误与名字规范的诊断文案）、创建/写入/正文与 frontmatter patch/完整替换/`skill_write_file`/`skill_delete`（含嵌套子技能与文件索引级联清理）、摘要冲突、只读根拒绝、穿越与超长路径拒绝、symlink 技能目录被读写工具拒绝、根级 symlink 越界不暴露元数据、原子写无临时文件残留、写后重读一致与索引更新、外部修改的 mtime 刷新、并发写的 `expected_digest` 乐观锁与并发读不读半截文件、两个 `Library` 实例共用同库的退化行为、UDS HTTP MCP 上的 SEP-2640 方法（`skills/list`、`skills/get`、`resources/list`、`resources/read`、`resources/directory/read`）、工具面按端点裁剪（只读/写/dangerous）、工具面成功/失败文本、`page_size` 分页游标（含无效游标与越界游标）、`list_changed` 通知、环境变量 `IRIS_SKILL__INCLUDE_NESTED`。
- CLI 冒烟测试：真实启动 `skill serve`（Unix 套接字、0660 权限与清理）、经 UDS
Streamable HTTP MCP 握手/列工具/调用、读/写/dangerous 端点权限与工具面、
`IRIS_SKILL__READ_ONLY` 只绑定读端点、SIGTERM 优雅退出并删除套接字。

## 已知限制与待确认点

- 没有文件监视器：索引刷新依赖启动扫描、写工具更新与请求前的 mtime 检查（见「索引何时刷新」）；深层支持文件变更可能延迟到重启或技能目录/`SKILL.md` 变化。
- 启动全量扫描会为支持文件流式计算 `sha256:` 摘要并写入 SQLite；大技能（如 39 MB）首次启动会有一次读盘开销，后续请求只读元数据。若需要可改为惰性计算或配置开关。
- 写工具只通知当前 MCP 连接；没有跨连接广播；同一 SQLite 库被多个 `skill serve` 进程共用时只依赖 SQLite 与文件系统原子性，没有跨进程互斥（正常部署应为单实例 + 套接字互斥）。具体退化：每个进程有独立的写锁与 SQLite 连接；拿陈旧摘要的写入仍会被拦住（摘要校验以磁盘上的 `SKILL.md` 为准，不看索引新鲜度）；但两个进程同时用同一摘要写时可能都通过，后写覆盖前写（磁盘上始终是某一方的完整文件，原子 rename）；SQLite 忙时返回 `db_error`。各实例的索引在下次刷新（mtime 检查）后收敛到磁盘当前内容。
- 重名技能采取「全部保留 + 按名加载报候选」策略而非遮蔽；调用方按 `source`/`uri` 区分。
- 不执行技能脚本，也不在工具输出中暴露本地真实路径（规范路径存在 SQLite 中）；若 irish 需要运行 `scripts/`，需要后续决定是否返回 `base_dir`/真实路径以及逐技能用户批准流程。
- 未做项目级技能目录的自动发现与 trust gate；项目根通过配置显式加入。
- SEP-2640 的 2026-07-28 无初始化握手模式未在自动化测试中覆盖（测试客户端使用 2025-11-25 握手）；缓存提示已显式设置，旧协议下由 rmcp 按规范剥离。
- `skill_delete` 会递归删除整个技能目录，虽然有 `expected_digest` 保护，仍需调用方谨慎。
- 未集成 `npx skills` 的 lock 文件检测；建议不要把由它管理的目录设为可写根。
- 非 UTF-8 文件名跳过并诊断；非 UTF-8 `SKILL.md` 有损解析并诊断。

### 接入 infer 智能体

irish 是交互 shell，AI 聊天经 A2A 调 `infer`，自己不再装配 MCP 工具；把 skill 挂给智能体要写在 `infer` 的 `IRIS_INFER__AGENTS` 环境变量里：

```sh
IRIS_INFER__AGENTS='[
  {
    "id": "sandbox",
    "name": "沙盒",
    "model": "deepseek-chat",
    "default": true,
    "mcp": [
      {
        "name": "skills",
        "url": "http://localhost/mcp",
        "socket": "~/.agents/skill.sock",
        "prefix_tools": true
      }
    ]
  }
]' infer serve
```

上面的 `socket` 指向读端点（只有四个读工具）。需要写技能时把 `socket` 换成
`~/.agents/skill.sock.write`（不含 `skill_delete`）；需要删技能时先在 skill 的
环境变量里设 `IRIS_SKILL__DANGEROUS=true`，再把 `socket` 换成
`~/.agents/skill.sock.dangerous`。

infer 通过 `core::tool::McpServer` 把 MCP tools 转成 `DynamicTool`，因此可立刻使用 `skills_list`/`skill_load`/`skill_read`/`skill_validate`（以及按需显式接写端点）。二期可在 `core` 基于 `rmcp::Peer<RoleClient>` 暴露 `skills/list` 等原生 SEP-2640 客户端能力，并把第 1 层元数据注入 `<available_skills>`、按 origin 标注不可信内容、在激活时校验 digest 与逐技能批准；这些是待确认的产品决策。
