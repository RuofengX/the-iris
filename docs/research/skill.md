# the-iris skill 技能库调研报告（只读）

> 历史调研：本书记录当时的调研结论；当前实现与决策以代码和 [`overview.md`](overview.md) 为准。

结论先行：**不要自造技能格式，也不要自造 MCP 协议层。** 上游 `rmcp` 3.12/3.13 已内置 SEP-2640 Skills 扩展（`skills/list`、`skills/get`、`resources/directory/read` 与 `Skill` 类型、客户端方法）；Agent Skills 的 `SKILL.md` 规范已稳定。真正需要自研的只有「多根目录聚合、symlink、大技能、写回、文件监视」这层胶水，因为 `rmcp` 自带的 `SkillCatalog` 是单根、拒 symlink、512 文件/16 MiB 硬限、全量字节快照、不可写，和本机真实语料冲突。

本报告已核实：项目当前 `Cargo.toml` 请求 `rmcp = "3.12"`，`Cargo.lock` 实际解析为 **rmcp 3.13.0**；本地缓存同时有 3.12.0/3.13.0，两者 `model/skill.rs` 与 `handler/server/skill_catalog.rs` 内容完全一致（diff 无输出）。项目当前未启用 `skills-fs` 特性，`Cargo.lock` 里没有 `yaml_serde`、`cap-std`、`cap-fs-ext`。

---

## 1. 传统 skills 文件夹：规范、目录结构、搜索路径与各客户端差异

### 1.1 规范与来源

- 规范主页与完整格式：https://agentskills.io/specification
- 客户端实现指南（渐进披露、发现、激活、上下文管理）：https://agentskills.io/client-implementation/adding-skills-support
- 规范仓库：https://github.com/agentskills/agentskills
- 参考校验器 `skills-ref`（Python，仅演示用，非生产）：https://github.com/agentskills/agentskills/tree/main/skills-ref
- MCP 侧的 Skills 扩展：SEP-2640（Final，`io.modelcontextprotocol/skills`）
  - https://modelcontextprotocol.io/extensions/skills/overview
  - https://skills.extensions.modelcontextprotocol.io/specification/beta/skills
  - https://modelcontextprotocol.io/seps/2640-skills-extension

### 1.2 `SKILL.md` 格式（规范核实）

目录结构（只有 `SKILL.md` 必需，其余任意）：

```text
skill-name/
├── SKILL.md          # 必需：YAML frontmatter + Markdown 正文
├── scripts/          # 可选：可执行代码
├── references/       # 可选：按需加载的文档
├── assets/           # 可选：模板、图片、数据
└── ...               # 任意其他文件/目录
```

Frontmatter 规范字段：

| 字段 | 必填 | 约束 |
| --- | --- | --- |
| `name` | 是 | 1–64 字符；unicode 小写字母/数字/连字符；不能以 `-` 开头或结尾；不能有 `--`；必须与父目录名一致 |
| `description` | 是 | 1–1024 字符；说明做什么和何时使用 |
| `license` | 否 | 短字符串或随附 LICENSE 文件名 |
| `compatibility` | 否 | 最多 500 字符，环境要求 |
| `metadata` | 否 | 字符串键值映射（规范说仅字符串值） |
| `allowed-tools` | 否 | 空格分隔的工具名字符串（实验性） |

渐进披露三层（规范核实）：

| 层级 | 内容 | 加载时机 | 预算 |
| --- | --- | --- | --- |
| 1 Metadata | `name` + `description` | 会话开始，所有 skill | 约 50–100 tokens/skill |
| 2 Instructions | 完整 `SKILL.md` 正文 | 任务匹配、激活时 | 推荐 < 5000 tokens |
| 3 Resources | `scripts/`、`references/`、`assets/` 等 | 正文引用时按需读取 | 按需 |

其他规范建议：`SKILL.md` 保持 500 行以内；文件引用用相对于 skill 根的路径、保持一层深度；不提供 JSON Schema（表格本身就是规范面）；规范不规定磁盘路径。

### 1.3 本机真实实例（核实路径）

`~/.agents/skills`（21 个顶层目录，含 2 个非 skill 目录 `scripts/`、`references/`）：

- `archify`：`SKILL.md` + `bin/*.mjs` + `schemas/` + `examples/` + `references/` + `assets/` + `brand-marks/` + `delta/`，206 文件 / 8.6 MB；frontmatter 有 `license`、`metadata.version/author/based_on`。
- `rust-advanced`：`SKILL.md` + `references/*.md` + `agents/openai.yaml`；frontmatter 的 `metadata.triggers` 是列表。`agents/openai.yaml` 是 Codex 可选元数据。
- `humanizer-zh`：`allowed-tools` 是 YAML 列表，`metadata` 有 `trigger`/`source`。
- `design-taste-frontend`：`hooks.Stop` 复杂嵌套 YAML，1631 文件 / 39 MB（其中 `assets/` 37 MB）。
- `impeccable`：64 文件 / 24 MB；`metadata.version: 4.8.1`（YAML 数字，不是字符串）。
- `xiaohongshu-cli`、`bilibili-cli`：顶层额外有 `author`、`version`、`tags`。
- `improve-codebase-architecture`：`disable-model-invocation: true`。

`~/.pi/agent/skills`：

- 12 个 symlink（指向 `../../../.agents/skills/<name>`，其中 8 个是 dangling），1 个指向 `~/Coding/subpi/skills/tower`。
- 真实目录 `pi-extension-update-audit`：`SKILL.md` + `scripts/audit.sh` + `references/known-benign-findings.md`，`allowed-tools` 为 YAML 列表。
- `police-skills`：1127 文件 / 33 MB；根有 `SKILL.md` 与 `AGENTS.md`，内部还嵌了 **140+ 个嵌套 `SKILL.md`**；嵌套 frontmatter 有 `origin`、`version`、`compatibility`（列表）、`allowed-tools`（列表）、`metadata.domain/tool_count/guide_count`。

`~/.codex/skills/.system/`：`imagegen`、`openai-docs`、`plugin-creator`、`review-agent`、`skill-creator`、`skill-installer`，注意 `.system` 是隐藏目录。

外部 khala：`khala/skill/khala-write/SKILL.md`，仅 `SKILL.md`，frontmatter 只有 `name`/`description`。

本机语料统计（实测脚本扫描上述 4 个根，共 165 个 `SKILL.md`）：

- 顶层字段出现次数：`name` 165、`description` 165、`metadata` 149、`allowed-tools` 139、`version` 139、`origin` 137、`compatibility` 137、`argument-hint` 7、`license` 6、`author` 2、`tags` 2、`disable-model-invocation` 1、`hooks` 1。
- 165 个文件名均与父目录名一致、均满足小写/数字/连字符规则；但描述最长 1141 字符（超过规范 1024），`allowed-tools` 大量是 YAML 列表而非规范要求的字符串，`compatibility` 有列表形式。**严格规范校验器会拒掉其中一部分真实 skill。**

### 1.4 各客户端搜索路径与差异（核实）

| 客户端 | 全局路径 | 项目路径 | 其他/规则 | 来源 |
| --- | --- | --- | --- | --- |
| Agent Skills 约定 | `~/.agents/skills/` | `<project>/.agents/skills/` | 规范不规定路径；`.agents/skills/` 是广泛采用的跨客户端约定；同名冲突时项目优先，并记录 warning | https://agentskills.io/client-implementation/adding-skills-support |
| Claude Code | `~/.claude/skills/`（以及 `~/.claude/skills/synced/`） | `.claude/skills/`（向上到 repo root 每一级） | 企业托管目录、插件命名空间；官方表格没有 `.agents/skills`；支持 symlink 并按目标去重；优先级 Enterprise > 个人 > 项目；监听变化；所有 frontmatter 字段可选；未知字段忽略；约 20 个扩展字段；v2.1.331+ 支持 MCP 服务器提供 skills，但忽略 `allowed-tools`/`hooks`/`model`/`context`/`metadata` 等字段 | https://code.claude.com/docs/en/skills ；https://code.claude.com/docs/en/claude-directory |
| Codex | `$HOME/.agents/skills`；系统内置；`/etc/codex/skills` | `$CWD/.agents/skills`、每级父目录到 `$REPO_ROOT/.agents/skills` | 同名 skill 不合并；支持 symlink；旧路径 `~/.codex/skills`、项目 `.codex/skills` 已标 deprecated；初始列表预算默认 2% 模型上下文（未知窗口时 8000 字符）；`[skills].max_context_tokens` 可调；自动检测变化；可选 `agents/openai.yaml` | https://developers.openai.com/codex/skills |
| pi | `~/.pi/agent/skills/`；`~/.agents/skills/` | `.pi/skills/`；`.agents/skills/` | 目录里有 `SKILL.md` 就当 skill 根、不再递归；跟随 symlink、断链跳过；realpath 去重；同名先发现者胜出；忽略隐藏目录、`node_modules`、`.git`；缺 description 不加载；缺 name 用目录名；`disable-model-invocation` 隐藏；`--skill` 显式路径 | https://docs.pi.dev/latest/skills ；源码 https://github.com/earendil-works/pi/blob/main/packages/coding-agent/src/core/skills.ts |
| OpenCode | `~/.config/opencode/skills`；兼容 `~/.claude/skills`、`~/.agents/skills` | `.opencode/skills`；兼容 `.claude/skills`、`.agents/skills` | 每个源最多向下 6 层；跳过隐藏文件/目录与 `node_modules`；含 `SKILL.md` 的目录算一个 skill、不向内搜索；源根单独 `.md` 也支持；`opencode.json(c)` 可配本地目录或 HTTP catalog；内置 `skill` 工具加载正文 | https://opencode.ai/docs/skills |
| 生态安装器 `npx skills` | `~/.agents/skills/` | `.agents/skills/` 或各 agent 专属目录 | 支持 80+ agent 的专属路径；本地 lock：`~/.agents/.skill-lock.json`（version 3，含 `skillFolderHash`），项目 `skills-lock.json`（v2，`computedHash`） | https://github.com/vercel-labs/skills |

**对项目的直接意义：**

- `~/.agents/skills` 是跨客户端事实标准，而且 `~/.agents` 已经是 the-iris 的共享用户目录（`chats`、`graphs` 默认都在这里）。把 skill 库主根设为 `~/.agents/skills` 最自然。
- 各客户端对同名冲突、symlink、嵌套、隐藏目录的策略并不一致，没有一份统一搜索规则可直接复制；服务端只能定义自己的规则并对冲突/跳过给出诊断。

---

## 2. 零拷贝读取：含义与实现选项

### 2.1 「零拷贝」在这里的实际含义

指不把技能目录复制/导入/转换成库内格式；索引只存路径、URI、frontmatter 元数据、文件清单与摘要；读时直接读源目录文件；写时写回源目录（可写根）；传统 `~/.agents/skills`、`~/.claude/skills`、`~/.pi/agent/skills`、`~/.codex/skills`、项目 `.agents/skills` 等原地可读。

### 2.2 实现选项对比

| 方案 | 做法 | 优点 | 问题 | 结论 |
| --- | --- | --- | --- | --- |
| A. 多根聚合索引（原地读+可写根写回） | 配置/自动发现多个根，扫描 `SKILL.md` 建索引；URI 带根别名前缀；读直接读源；写只写配置的可写根 | 真零拷贝；多客户端目录都可见；可按根设只读/可写 | 需要自写发现/索引/写回/监视；URI 和冲突规则要设计 | **推荐** |
| B. 多个 `rmcp::SkillCatalog` 实例 | 每根一个 `SkillCatalog` | 直接复用上游 | 单根 URI 默认 `skill://<path>/SKILL.md` 不含根名，多根同名 URI 冲突；`SkillCatalog` 自身限制太多 | 不直接用 |
| C. symlink farm | 把多根链接进统一目录 | 扫描简单 | 本机 `~/.pi/agent/skills` 本身有 12 个 symlink、8 个 dangling；`rmcp::SkillCatalog` 拒 symlink；写回指向混乱；易环 | 不推荐 |
| D. 导入/copy-in 仓库或 overlay | 写入库自有目录 | 可控 | 破坏零拷贝；与 `npx skills`/git 管理的技能目录脱节 | 不做默认 |
| E. 只读 bind mount / 挂载 | 系统配置 | 透明 | 需要系统权限，不适合普通用户进程 | 不做 |

### 2.3 直接复用 `rmcp::SkillCatalog` 的具体障碍（源码核实）

文件：`rmcp-3.13.0/src/handler/server/skill_catalog.rs`（与 3.12.0 相同）

- 只在 `skills-fs` 特性开启时存在，会引入 `cap-std`、`cap-fs-ext`、`yaml_serde`、`windows-sys` 等新依赖。
- `SkillCatalog::from_dir(root)` 单根；root 不存在直接报错；根级 `SKILL.md` 被跳过。
- 跳过所有 `.` 开头条目，`~/.codex/skills/.system` 会被整体忽略。
- 不跟随 symlink，`~/.pi/agent/skills` 下 12 个 symlink 技能全部无法加载。
- 每 skill 上限 512 文件 / 16 MiB，超限整个 skill 跳过；本机会被跳过：`design-taste-frontend`、`impeccable`、`police-skills`。
- 所有文件字节加载进内存快照，`reload()` 全量重扫；没有文件监视、没有写回、没有增量更新。
- 支持嵌套 skill：嵌套 skill 单独列出，同时文件属于外层 skill manifest；`police-skills` 嵌套 140+ 会撑爆列表和上限。

可取之处是安全模型：cap-std no-follow 打开 + 拒绝 FIFO/特殊文件 + 大小/数量限制 + mime 推断。可以借鉴其安全约束，但不建议把 `SkillCatalog` 当成多根目录索引后端。

### 2.4 多根聚合设计要点

**根与优先级（建议草案）：**

1. 用户根：`~/.agents/skills`（主，可写）；`~/.claude/skills`、`~/.pi/agent/skills`、`~/.codex/skills`（可选 `.system`）、`~/.config/opencode/skills`（只读）
2. 项目根：`<cwd>/.agents/skills` 等（向上查找到 repo root；建议仅在 workspace 受信任时加载）
3. 配置额外根：如 `skill/khala-write` 这类仓库内路径；只读/可写显式标注。

**命名与 URI：** SEP-2640 允许 `skill://<prefix>/<name>/SKILL.md`，前缀组织用（最后一段必须等于 skill `name`）。建议用 `skill://agents/archify/SKILL.md` 等根别名做命名空间，避免跨根同名 URI 冲突。工具以 `uri` 为主键，`name` 只是便捷查询（重名时返回候选并提示用 uri）。

**symlink 策略（需产品确认，建议默认跟随 + realpath 去重）：** Claude Code、Codex、pi 都跟随 symlink；断链作为诊断返回；同一真实目录被多个根指向只出现一次。安全：只服务索引过的 skill 内文件，canonicalize 后校验仍在 skill 目录内；写操作不跟随 symlink。

**忽略规则与边界：** 跳过隐藏目录（可配置例外如 `.system` 独立根）、`.git`、`node_modules`、ignore 文件（pi 做法）；限制深度（6 层）与目录/条目总数（参考 2000/20000 上限）。

**嵌套 skill：** 默认不把嵌套 `SKILL.md` 当独立 skill 列出（与 pi、OpenCode 一致，也避免 `police-skills` 140+ 爆炸），但仍作为父 skill 的支持文件；可加配置 `discover_nested`。

**文件监视：** 建议 `notify`（缓存有 8.2.2，当前 Cargo.lock 无）+ 去抖（评估 `notify-debouncer-full`）；变化后重扫受影响根并通知 `notifications/resources/list_changed`（rmcp 模型存在 `ResourceListChangedNotification`；服务器发送 API 未核实）。也可以先不做监视：每次请求按 mtime/目录版本惰性校验，或提供 `reload` 工具。

**写回：** SEP-2640 没有写方法，写入只能走自定义 MCP tools（或单独可写端点），与「读写分离」思路一致。默认只写 `~/.agents/skills`；不要默认写 `~/.pi/agent/skills`（多为 symlink）、`~/.codex/skills`、`~/.claude/skills`。不要改 `npx skills` 管理的目录（lock 文件里的 hash 会冲突）；标记「managed / read-only」。写操作要原子写、校验 frontmatter/name/路径无 `..`/无绝对路径/大小限制、不跟随 symlink、乐观并发（`expected_digest`）、返回新摘要/版本。**保留原始文本**：frontmatter 不能整段 YAML→JSON→YAML 重序列化，写回应基于原始文本或要求调用方提交完整 `SKILL.md` 文本。

**校验与 YAML 库：** 上游 `rmcp` 的 `skills-fs` 已依赖 `yaml_serde 0.10`（serde_yaml maintained by The YAML Organization，https://github.com/yaml/yaml-serde）。建议与 rmcp 保持同一 YAML 解析器，不引入第二套。`rmcp::model::SkillFrontmatter` 是 `{name, description, extra}`，能保留未知字段；`Skill::validate` 只检查结构规则，不检查 description 长度、`allowed-tools` 类型、目录名匹配。真实语料宽松：建议**读取宽松（能解析出 name/description 就服务，问题记为 diagnostic），校验分严格/宽松两档**（`skill_validate` 工具给出规范违规项）。第三方 `agent-skills` crate（Rust 0.4.0）只做解析校验且与 rmcp 概念重叠，不建议引入。

**权限：** 以当前用户身份读文件，遵循 OS 权限；读不到的文件/目录诊断后跳过；写权限由可写根控制；不执行 skill 内脚本。

---

## 3. 用 MCP 暴露技能库的现成做法

### 3.1 tools / resources / prompts 哪种合适

| 原语 | 适配性 | 依据 |
| --- | --- | --- |
| **resources + SEP-2640 扩展方法** | **标准、首选**。skill 文件作为资源，`skills/list` 列目录与 manifest，`skills/get` 单条，`resources/read` 读字节，`resources/directory/read`（可选）列目录；Claude Code 2.1.331+ 已支持 MCP skills | SEP-2640 规范；`code.claude.com/docs/en/skills` 的「Skills from MCP servers」 |
| **tools** | **必须同时提供**。多数 MCP 客户端/框架只接工具（the-iris 当前也是）；SEP-2640 没有写方法，写入只能走工具；工具可承载 `skill_search`、`skill_validate`、`skill_write` 等扩展能力 | `crates/core/src/tool/mcp.rs` 当前只把 MCP tools 转成 `DynamicTool` |
| **prompts** | 不适合作为主载体。`prompts/list`+`prompts/get` 是用户选择的模板，模型不能自主激活，也没有文件清单/校验/目录概念；可作为人工快捷入口的补充，v1 不做 | rmcp ServerHandler 默认 `list_prompts`/`get_prompt` 未实现 |

### 3.2 rmcp 3.12/3.13 已提供的能力（源码核实）

- 模型类型：`SKILLS_EXTENSION_ID = "io.modelcontextprotocol/skills"`、`SkillsCapability { directory_read }`、`SkillFrontmatter`、`SkillResource { uri, digest, size }`（`from_bytes`、`verify`）、`sha256_digest`、`SkillResources::Files(Vec<SkillResource>)|Dynamic`、`Skill { uri, frontmatter, resources, meta }`、`Skill::validate()`、`validate_skills`、`ListSkillsRequest/Result`、`GetSkillRequest/Result`、`ReadResourceDirectoryResult`（`ListResourcesResult` 别名）、`ResourceListChangedNotification`。
- 服务端（`src/handler/server.rs`）：`ServerHandler` 提供 `list_skills`、`get_skill`、`read_resource_directory`、`list_resources`、`read_resource`（默认 `method_not_found`）；能力：`ServerCapabilities::builder().enable_resources().enable_skills_with_directory_read().build()`；`SkillCatalog` 仅 `skills-fs` 特性。
- 客户端（`src/service/client.rs`）：`Peer<RoleClient>`（`ServerSink`）有 `list_skills`、`get_skill`、`read_resource_directory`、`list_resources`、`read_resource`、`list_all_skills`、`list_all_resources` 等；客户端方法会先检查服务器是否声明 skills 扩展，未声明返回 `-32601`。
- 结果构造：`paginated_result!` 宏生成的 `ListSkillsResult` 有 `result_type`、`next_cursor`、`ttl_ms`、`cache_scope` 字段；`with_all_items` 默认不填 `ttl_ms/cache_scope`；SEP-2640 规范说 2026-07-28 协议的结果必须带 `ttlMs` 和 `cacheScope`。服务器层是否在别处补填未完全核实，自研 handler 应显式 `.with_ttl_ms(...)`、`.with_cache_scope(...)`。

### 3.3 现成 skill MCP server / 生态实现评估

| 实现 | 语言/形态 | 能复用什么 | 结论 |
| --- | --- | --- | --- |
| `rmcp::SkillCatalog` | Rust 库 | 协议类型、校验、单目录只读目录服务、安全 no-follow 打开与 mime/大小限制 | 只复用类型/校验/协议方法；**不复用其目录遍历**（单根/拒 symlink/512 文件/16MiB/全量内存） |
| `skrills`（athola/skrills，crates.io 0.8.2） | Rust CLI + MCP server | 跨客户端路径适配、frontmatter 校验/修复、同步、token 分析、`cold-window` 监视；不在运行时注入 prompt | 产品目标是跨 CLI 同步与校验，不是服务本地技能库给 agent 按需加载；不嵌入 |
| `agent-skills` crate（Govcraft，0.4.0） | Rust 解析/校验库 | 严格/宽松解析、`LoadDiagnostic`、未知字段建议 | 与 rmcp 概念重叠且只做解析校验；不建议引入 |
| `Mirlon382/mcp_skills`（Python，MIT，0 星） | MCP server | 只读工具 `skills_list`/`skill_search`/`skill_load`/`skill_read_file` + `skill://` resources + `skills/list`；渐进披露排序 | 设计先例，不直接复用 |
| `github/github-mcp-server` 的 `pkg/skills`（Go） | Go 库 | `Registry`/`Publisher`、`ParseFrontmatter`、摘要校验、按可用工具过滤 skill、URI/MIME 规则 | 服务端规则参考，Go 代码不可直接用于 Rust |
| `exosomatic/skills-mcp`（Rust，Postgres+S3） | Rust MCP + REST | SEP-2640 实现，存储后端 Postgres/对象存储 | 不是本地零拷贝目录场景，不采用 |
| `agentskills/skills-ref`（Python） | 参考校验器 + `to-prompt` | `<available_skills>` XML 格式与校验规则 | 仅演示用途，参考用 |

### 3.4 建议的 MCP 表面（草案）

**A. 标准 SEP-2640 方法（给支持扩展的 host，例如 Claude Code 2.1.331+ 与后续 irish）**

- 服务能力：`resources` + `extensions.io.modelcontextprotocol/skills { directoryRead: true }`
- `skills/list`：每项含 `uri`、完整 frontmatter（原样透传额外字段）、完整 `resources` manifest（每个文件 `uri`、`sha256:` digest、size）
- `skills/get`：按 `SKILL.md` URI 返回单条
- `resources/read`：读 `SKILL.md` 或任一支持文件字节
- `resources/directory/read`：列目录直接子项（文件 + `inode/directory`）
- 结果带 `ttlMs`/`cacheScope`，分页支持 `cursor`
- URI 建议：`skill://<root-alias>/<name>/SKILL.md`，支持文件同前缀

**B. 兼容性工具（给当前 irish 和其它只接工具的客户端）**

只读工具：

| 工具 | 输入 | 输出 |
| --- | --- | --- |
| `skills_list` | 可选 `query`、`source`（根别名） | 每个 skill 的 `name`、`description`、`uri`、`source`；只返回元数据（第 1 层）；可选标记 `disable_model_invocation` |
| `skill_load` | `uri`（或 `name`，重名时报错并列候选） | `SKILL.md` 正文 + 元数据 + 文件清单（`references/...` 等，不预读） |
| `skill_read` | `uri` + 相对路径（必须在 manifest 内） | 单个支持文件内容（文本或 base64）；大小上限；拒绝 `..`/绝对路径/symlink 逃逸 |
| `skill_search` | `query` | 在 name/description（可选 body）里做简单子串/标签匹配；本机 20 个顶层技能不需要，若包含嵌套或用户技能多再启用 |
| `skill_validate` | `uri` 或 `name` | 诊断列表：规范违规、YAML 解析、文件数/大小超限、symlink/dangling |

写工具（默认关闭或独立端点）：

| 工具 | 输入 | 行为 |
| --- | --- | --- |
| `skill_create` | `name`、`description`、`body`、可选 frontmatter 字段 | 在可写根创建目录 + `SKILL.md`；返回 uri/摘要 |
| `skill_write` | `uri`、完整 `SKILL.md` 文本（或 body + frontmatter patch）、`expected_digest` | 原子替换；校验；并发冲突拒绝 |
| `skill_write_file` | `uri`、相对路径、内容、`expected_digest`（可选） | 写支持文件；路径校验；大小上限 |
| `skill_delete` | `uri`、`expected_digest` | 删除（可推迟，风险较高） |

写入后应更新索引并通知 `list_changed`；返回新的 digest。

**渐进披露与上下文预算（irish 侧）：**

- 第 1 层：只把 `name + description`（必要时带 `uri`/origin）注入系统提示词或 `skills_list` 工具描述。规范估算 50–100 tokens/skill；本机顶层约 20 个 → 约 1k–2k tokens，可接受；若把 `police-skills` 嵌套 140+ 也列出，总数 165 × 50–100 = 8k–16k tokens，会超 Codex 默认 2% 预算，所以默认只列顶层是必要的。
- 第 2 层：模型调用 `skill_load` 或 host 自己的 skill 加载路径，才读 `SKILL.md` 正文；建议返回时包裹 `<skill_content name="...">` 并附 skill 目录/URI 与资源清单，且不预读资源。
- 第 3 层：模型按需要 `skill_read` 或读 resources/目录。
- 过滤：`disable-model-invocation: true` 的 skill 从目录隐藏；项目技能受 trust gate 控制；超预算先截 description，再省略并警告；已加载的 skill 内容应从上下文压缩中豁免，同一会话重复激活去重。

**irish 如何发现并按需加载（现状核实 + 建议）：**

- 现状：`crates/irish/src/main.rs` 的 `build_tools()` 遍历 `config.mcp.servers`，用 `core::tool::McpServer::connect` 拿 `tools()` 包成 `DynamicTool`；`crates/core/src/tool/mcp.rs` 只暴露 `tools(prefix)`，没有暴露 resources/skills。`rig-rmcp` 0.46.0 的 `McpConnection` 有 `resources()`、`read_resource()`、`resource_context()`，但没有 skills 包装；`McpConnection::peer()` 返回 `ServerSink = Peer<RoleClient>`，可直接调 `peer.list_all_skills()`、`peer.get_skill(...)`、`peer.read_resource(...)`。
- 建议分两期：一期把 skill 服务当普通 MCP server，通过 `skills_list`/`skill_load`/`skill_read` 工具接入，irish 不改代码即可用；二期在 `core` 暴露 skills 客户端（基于 rmcp Peer），irish 注入 `<available_skills>`、激活工具校验后加载正文、按 origin 标注（SEP 安全要求：MCP 提供的 skill 内容视为不可信输入，必须带服务器标识；执行宿主代码/放行 `allowed-tools` 需逐 skill 用户批准）。

---

## 4. 与 AGENTS.md 生态、外部 khala 仓库 `skill/khala-write` 的关系

- AGENTS.md（https://agents.md/ ）是常驻加载的项目/全局说明；skill 是按任务匹配后才加载的渐进披露指令包。Claude Code 文档明确说长成流程的段落应迁到 skill。不建议 v1 把 AGENTS.md 混进 skill 库；`police-skills/AGENTS.md` 在通过 skill 库提供给模型时只是一份普通支持文件，不应自动当指令注入。
- 外部 khala 的 `skill/khala-write` 是 SEP-2640 的动机示例：把 server 使用说明和 server 一起分发。当前 the-iris 的 Rust khala crate 尚未包含它。新架构里建议单一真源仍放 khala 仓库（或 the-iris 的 khala crate 资源目录），skill 库通过只读根索引（零拷贝，不复制第二份）；或由 khala MCP server 自己声明 skills 扩展服务 `khala-write`，skill 库只负责多根聚合。两种方案不要同时维护两份文本。

---

## 5. 结论、推荐实现路径、风险与待确认问题

### 5.1 推荐路径

1. **协议与模型全部复用 `rmcp`**：使用 `rmcp::model::{Skill, SkillFrontmatter, SkillResource, SkillResources, validate_skills, sha256_digest}` 等类型；服务端实现 `list_skills`/`get_skill`/`read_resource_directory`/`list_resources`/`read_resource`；客户端用 `Peer<RoleClient>` 方法；YAML 用 `yaml_serde = "0.10"`（rmcp 同款）。
2. **只自研「多根目录服务」这一层**（按项目规则在提交信息写明为什么不复用 `SkillCatalog`）：多根发现与配置、根别名 URI 命名空间、symlink 跟随/去重/断链诊断、忽略规则与扫描边界、嵌套策略；惰性读取（不把全量语料常驻内存）；文件监视与 `reload`；可写根、原子写、并发校验、原文本 frontmatter 保留；宽严分档校验与 diagnostics。
3. **双表面**：SEP-2640 标准方法与 resources（给 Claude Code 等原生 host 与后续 irish）；兼容工具面 `skills_list`/`skill_load`/`skill_read`/`skill_validate` + 单独写工具（默认关闭或独立端点）。
4. **irish 分期接入**：一期 skill 服务当普通 MCP server，通过工具加载，无需改 irish；二期 `core` 暴露 skills 客户端（基于 rmcp Peer），irish 注入第 1 层目录、激活工具校验后加载正文、控制预算与 origin 标注。
5. **服务形态**：参考 khala 的 `serve` + `mcp`（Unix 套接字 + stdio 代理）模式可以共享监视与写状态、多客户端看到同一索引；若只服务 irish，简单 stdio server 也够用。这是待确认项。

### 5.2 主要风险

1. **规范严格 vs 真实语料宽松**：本机 165 个 `SKILL.md` 有多处超 1024 description、列表型 `allowed-tools`/`compatibility`、`hooks` 等扩展字段；必须宽松加载 + 诊断，写回保留原文本。
2. **`rmcp::SkillCatalog` 不可直接用于多根零拷贝**：单根、隐藏目录跳过（丢 `.codex/skills/.system`）、拒 symlink（丢 `~/.pi/agent/skills` 12 个技能）、512 文件/16 MiB 直接跳过、全量内存快照、无 watch/无写回。
3. **写回与包管理器冲突**：`npx skills` 的 lock 文件依赖 hash 检测本地变更；只写可写根、保留 digest 并发检查。
4. **安全**：SEP-2640 明确 skill 内容是 prompt-injection 面：不可信输入、origin 必须可见、`allowed-tools`/hooks 不能隐式生效、执行宿主代码需逐 skill 用户批准、跨服务器读需审批。服务端还要防路径穿越、symlink 逃逸、FIFO/特殊文件、超大文件 DoS；项目级技能需 workspace trust gate。
5. **脚本执行语义**：skill 正文常写相对路径脚本；走 MCP 时模型只看到虚拟 URI，irish 与 skill 服务同机时若要运行脚本需要返回真实 `base_dir` 或通过本地文件工具读；跨机器/严格隔离时脚本无法直接运行。需要产品明确。
6. **上下文预算**：顶层 20 个约 1–2k tokens；算上 `police-skills` 140+ 嵌套会到 8k–16k tokens。必须默认只列顶层、截断 description、设总量上限，支持 `disable-model-invocation` 隐藏。
7. **协议版本与缓存提示**：SEP-2640 基于 2026-07-28；rmcp 客户端要求服务器声明 skills 扩展；`with_all_items` 不填 `ttlMs/cacheScope`，需显式设置并实测。
8. **新依赖与构建**：启用 `skills-fs` 会新增 `cap-std`、`cap-fs-ext`、`yaml_serde`、`windows-sys`；`notify` 也需新增。当前 `Cargo.lock` 都没有，需在 nix devShell 验证。

### 5.3 待确认问题

1. **服务形态与归属**：skill 是新 crate（独立二进制，`serve`/`mcp` 两角色抄 khala 模式）还是 khala/irish 内的模块？需要常驻守护进程共享索引与监视，还是每个客户端一个 stdio 进程？
2. **扫描根与优先级**：默认扫哪些根？项目根是否只在 trust 时加载？是否扫 `~/.codex/skills/.system`？同名冲突策略？symlink 默认跟随吗？
3. **可写根与写操作**：默认只允许写 `~/.agents/skills` 吗？要不要 `skill_delete`？是否禁止修改 `npx skills`/git 管理的目录？写工具是否放独立端点/开关？
4. **嵌套 skill 策略**：默认不列出嵌套还是按 SEP 全部列出？`police-skills` 这种大知识库 + 子技能如何展示？
5. **大技能上限**：按 SEP 512 文件/16 MiB 拒绝，还是放宽并惰性读取？三个大技能在 irish 里必须可用吗？
6. **irish 是否需要原生 host 能力**：只靠工具还是系统提示词放 `<available_skills>` + 激活/校验/审批？是否逐 skill 用户审批与 digest 校验？
7. **脚本执行**：irish 是否需要运行 skill 里的 `scripts/`？同机返回真实路径还是只读 MCP resources？
8. **khala-write 的单一真源**：继续放外部 khala 仓库 `skill/` 由 skill 库只读索引，还是迁入 the-iris 的 khala crate / 由 khala MCP server 自己通过 skills 扩展提供？
9. **AGENTS.md**：确认 v1 不纳入 skill 库还是统一暴露？

### 5.4 核实与推测的边界

- **已核实**：rmcp 3.12.0/3.13.0 的 skill 类型、ServerHandler 方法、客户端方法、`skills-fs` 特性与 `SkillCatalog` 实现细节；the-iris Cargo.toml 请求 3.12、Cargo.lock 为 3.13.0、未启用 `skills-fs`、无 yaml/cap 依赖；本机各 skills 目录的路径、文件数、大小、symlink、frontmatter 字段统计与嵌套情况；`core`/`irish` 当前 MCP 接入方式；外部 khala 的 `skill/khala-write`；Agent Skills 规范与客户端实现指南；SEP-2640 规范；Claude Code、Codex、pi、OpenCode 官方文档与 pi 源码；AGENTS.md 官网；vercel-labs/skills 的支持矩阵与 lock 格式；crates.io 上的 skrills/agent-skills 等。
- **部分/第三方来源**：Codex 旧路径 deprecated 状态与「不读 `.claude/skills`」来自 PR/第三方汇总；pi 各根之间精确加载顺序分处源码与文档；OpenCode 的 `permission.skill` 来自第三方文章；rmcp 服务器层是否在其它位置自动补 `ttlMs/cacheScope` 未完全确认；rmcp 服务器发送 `list_changed` 的 API 名称未核实。
- **未核实/推测**：除 Claude Code、rmcp、Python SDK 之外的客户端对 SEP-2640 的支持矩阵；`notify-debouncer-full` 版本/可用性；skill 服务最终形态（取决于 5.3 第 1 条）。
