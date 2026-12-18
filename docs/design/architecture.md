# 架构总览

这份文档把 the-iris 的整体结构放在一张图上：六个服务/库 crate（另有一个 e2e 测试 crate）与独立的 Windows 桌面端 `iris-app/` 各自做什么、进程与权限怎么摆、有哪几个入口、一次对话怎么走、卡片怎么来怎么改、irisOS 首次启动做什么、以及哪些边界是设计上就不能越过的。细节以各专题文档为准（末尾有索引）。

一句话：一台带 rootless Podman 沙盒的 Fedora bootc appliance，登录即 `irish`；行首 `:` 在沙盒里问智能体，`::` 在本机问；所有推理经 A2A 交给独占模型密钥的 `infer`；智能体（卡片）可运行时增删改并落盘；沙盒、技能、图谱、推理都是同一套本机 UDS 上的标准服务。

## 1. 系统全景

### 1.1 六个 crate、e2e 与 irisOS

| 组件 | 位置 | 职责 | 形态 |
| --- | --- | --- | --- |
| `core` | `crates/core` | 公用抽象：`Context`、`Inference` 推理循环、`SessionStore`、HTTP MCP 客户端与工具适配、A2A 卡片工具与调用助手、模型构造、安全文件（`safe_fs`）、守护进程脚手架 | 库 |
| `infer` | `crates/infer` | A2A 推理服务：单进程多智能体，每张卡片挂 JSON-RPC 与 HTTP+JSON/REST 两个绑定，卡片注册表落 `cards_db`（含卡片自带 `mcp`），会话落 `infer.db`，独占 provider 密钥 | 进程 `infer serve` |
| `irish` | `crates/irish` | 人机对话：以 `brush-core` 为内核的交互 shell，普通命令本地执行，AI 聊天走 A2A 调 `infer` | 进程（登录 shell） |
| `khala` | `crates/khala` | 图推理框架：SQLite 三库（图/经验/方法），秘密图 id，读/写/节点三套 MCP 端点，节点推理经 A2A 交 `infer` | 进程 `khala serve` |
| `skill` | `crates/skill` | 技能库 MCP 服务端：多根聚合 `SKILL.md`、SQLite 索引、读/写/dangerous 三端点 | 进程 `skill serve` |
| `boxes` | `crates/boxes` | 多后端沙盒 MCP 服务（原 agentbox）：Podman（irisOS 原生）/ Docker / SSH 引擎与上游 boxes MCP 转发，每租户一容器 + 宿主持久工作目录，`shell` 与 `fs_*` 工具 | 进程 `boxes serve` |
| `e2e` | `crates/e2e` | 跨服务端到端测试：起真实 UDS/TCP 服务，推理模型用 rig 的 `MockCompletionModel` 脚本；不进入运行镜像 | 测试 crate |
| `iris-app` | `iris-app/` | Windows 10+ 桌面智能体（独立 Cargo 工作区）：GPUI Kit 1.0 界面，集成 infer / boxes / khala；三个服务同样走本机原生编译，由应用自己拉起并连接 | 应用 `iris-app.exe` + 原生 `infer`/`boxes`/`khala` |
| irisOS | `irisos/` | Fedora bootc 45 镜像、四个 systemd 单元、sysusers/tmpfiles、`provision.sh` 与 `render-config.py`、纯 qemu 验证机 `vm-verify/`（云镜像）与 `bootc-verify/`（真 bootc 镜像） | 部署 |

### 1.2 依赖方向

箭头从依赖方指向被依赖方。两个硬约束：**所有服务都依赖 `core`**，而 **`irish` 与 `khala` 互不依赖**（它们是两个平行的上层使用者，都只通过 A2A 与本机 UDS 对接，不共享代码）。

```mermaid
flowchart TB
    subgraph crates["Rust 工作区：六个服务/库 crate（e2e 为测试 crate）"]
        core["core：公用抽象"]
        infer["infer：A2A 推理服务"]
        irish["irish：交互 shell"]
        khala["khala：图推理框架"]
        skill["skill：技能库 MCP 服务端"]
        boxes["boxes：沙盒 MCP 服务端"]
    end

    subgraph irisos["irisOS：镜像与部署"]
        deploy["systemd 单元、sysusers/tmpfiles、provision.sh、render-config.py"]
    end

    rig["rig-core、rig-sqlite、rig-rmcp"]
    proto["rmcp、a2a-lf、a2a-server-lf、a2a-client-lf"]
    podman["rootless Podman，经 bollard"]
    brush["brush-core、brush-interactive、ratatui"]

    infer --> core
    irish --> core
    khala --> core
    skill --> core
    boxes --> core

    core --> rig
    core --> proto
    infer --> proto
    irish --> proto
    khala --> proto
    skill --> proto
    boxes --> proto
    boxes --> podman
    irish --> brush

    deploy -.->|"环境变量配置"| infer
    deploy -.->|"启用用户服务"| boxes
    deploy -.->|"启用用户服务"| skill
    deploy -.->|"启用用户服务"| khala
    deploy -.->|"渲染 profile 脚本"| irish
```

- 各 crate 都是独立进程，各自只读自己的 `IRIS_<CRATE>__*` 环境变量，不读配置文件、没有 `--config`；`irisos.toml` 是部署层的唯一来源，由 `render-config.py` 翻译成 systemd drop-in。
- 事件、协议与类型直接透传上游（`rig_core::streaming::Item<StreamEvent>`、`rmcp` 的 `ServerHandler`、`a2a_lf` 的协议类型），自研只限项目独有的编排（上下文作为唯一状态、推理循环、对话文件格式、安全文件策略与终端/屏幕胶水层）。
- `skill` 与 `boxes` 除 `core` 之外直接用 `rmcp` 提供自己的 MCP 服务端；`irish` 与 `khala` 也直接用 `rmcp` 做本机 MCP 端点。
- `e2e` 是测试 crate，依赖 `infer`/`irish`/`khala`/`skill`/`core` 的公开 API 与 rig 的 mock 模型，不进入运行镜像。

## 2. 进程与权限拓扑

`iris-infer` 是唯一的系统服务；`iris-boxes`、`iris-skill`、`iris-khala` 是主用户 `iris` 的 `systemd --user` 服务（配合 `enable-linger`）；`irish` 不是常驻服务，而是 `iris` 与 `root` 的登录 shell。系统服务（UID `iris-infer`）要连用户服务（UID `iris`）的套接字，所以有一个共享组与一个共享目录。

```mermaid
flowchart TB
    subgraph system["系统会话 PID 1"]
        infer["iris-infer.service：infer serve，User=iris-infer"]
        creds["加密凭证 iris-infer-api-key，明文只在服务的 CREDENTIALS_DIRECTORY"]
        infer -.-> creds
    end

    subgraph chan["共享通道 /run/iris/sockets：root:iris-services，3775 setgid+sticky"]
        s_infer["infer.sock，0660"]
        s_boxes["boxes.sock，0660"]
        s_skill["skill.sock 与 skill.sock.dangerous，0660"]
        s_khala["khala.sock 与 khala.sock.write，0660"]
        s_nodes["khala-nodes：主用户:iris-services，2710，每尝试随机套接字 0660"]
        s_local["irish-随机/随机.sock，0660，:: 时懒启动"]
    end

    subgraph usess["用户会话 systemd --user：User=iris，已 enable-linger"]
        boxes["iris-boxes.service：boxes serve"]
        skill["iris-skill.service：skill serve"]
        khala["iris-khala.service：khala serve"]
        podman["podman.socket（rootless）"]
        boxes --> podman
    end

    shell["irish：iris 与 root 的登录 shell，非常驻服务"]
    tenants["IRIS_BOXES__TENANTS：租户 uids 白名单"]

    infer -->|"监听本机 A2A"| s_infer
    infer -->|"按请求 MCP 连 boxes"| s_boxes
    infer -->|"按请求 MCP 连 skill"| s_skill
    infer -->|"按请求 MCP 连 khala"| s_khala
    infer -->|"节点推理连随机套接字"| s_nodes
    boxes -->|"监听"| s_boxes
    skill -->|"监听读端点"| s_skill
    khala -->|"监听读与写端点"| s_khala
    khala -->|"每尝试监听节点端点"| s_nodes
    shell -->|"A2A 连 infer"| s_infer
    shell -->|":: 时懒启动本机 shell MCP"| s_local
    boxes -.->|"每个 MCP 请求按连接方 SO_PEERCRED uid 校验"| tenants
```

- **共享组 `iris-services`**：`irisos/sysusers/iris.conf` 创建，`provision.sh` 把 `iris-infer` 与主用户 `iris` 都加进去。
- **共享目录 `/run/iris/sockets`**：`root:iris-services`，`3775`（setgid + sticky）。组可写才能让组内服务在这里建自己的套接字；setgid 让新建套接字继承属组 `iris-services`；sticky 阻止同组进程删除或顶替别人的套接字（例如 `infer.sock`、`boxes.sock`）。
- **套接字权限固定 `0660`**：属组由父目录的 setgid 继承，没有 `socket_mode` / `socket_group` 配置项。需要跨 UID 时用 `SOCKET_DIR` 类变量只替换目录、保留原文件名。
- **节点目录 `khala-nodes`**：`主用户:iris-services`，`2710`（组内可穿过但不可列目录，不能枚举 attempt token）；每尝试一个随机套接字（路径本身即凭据）。它不在 `tmpfiles` 里，因为属主是首次启动才创建的主用户，由 `provision.sh` 建。
- **`IRIS_BOXES__TENANTS`**：boxes 每个请求都按连接方 `SO_PEERCRED` 的 uid 校验路径里的租户。`uids` 非空时完全按列表；未列出或 `uids` 为空只允许守护进程自身 uid。`irisos.toml` 里的 uid 可写数字或符号 `root`/`primary`/`breakglass`/`infer`，渲染时按本机实际 uid 替换。
- **`iris-infer` 的加固**：`ProtectHome=yes`（infer 不碰任何人的家目录）、`ProtectSystem=strict` 加 `ReadWritePaths=/run/iris/sockets`、`UMask=0077`、`MemoryDenyWriteExecute=yes`、`SystemCallFilter=@system-service`、`RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK`（保留模型网关与 DNS）；不设 `PrivateNetwork=yes`，因为 infer 要出网。
- **用户服务的加固**：`iris-skill` 与 `iris-khala` 用 `ProtectSystem=strict` 加 `ReadWritePaths` 放开 `~/.agents` 与共享套接字目录（不设 `ProtectHome=yes`，否则读不到 `~/.agents`）；`iris-boxes` 不套这些沙箱选项，因为它们会阻断 rootless Podman 所需的 user namespace。

## 3. 入口与路由

### 3.1 infer

两个入口共用同一套 A2A 路由，区别只在外层：

| 入口 | 位置 | 鉴权 | 路由 |
| --- | --- | --- | --- |
| 本机 UDS | `IRIS_INFER__SOCKET`，默认 `/run/iris/sockets/infer.sock` | 免鉴权，主体 = 连接方 `SO_PEERCRED` uid | `/.well-known/agent-card.json`（根卡片，指向 `default` 智能体）、`/agents/{id}/.well-known/agent-card.json`、`/agents/{id}/jsonrpc`、`/agents/{id}/rest`（及其子路径）、`/healthz` |
| 对外 HTTP | `IRIS_INFER__HTTP__LISTEN` 非空才开（默认关闭） | 除 `/healthz` 外都要 `Authorization: Bearer <token>`，token 来自 `IRIS_INFER__HTTP__TOKEN_FILE`；主体 = token 摘要 | 同上，外加卡片增删改查 `GET /cards`、`POST /cards`、`GET /cards/{id}`、`PUT /cards/{id}`、`DELETE /cards/{id}` |

- 本机入口**没有** `/cards`：卡片增删改查只对外 HTTP 入口开放。
- 每张卡片的 `AgentCard` 同时声明两个接口：`supportedInterfaces` 第 0 位 JSONRPC（`<base>/agents/{id}/jsonrpc`），第 1 位 HTTP+JSON（`<base>/agents/{id}/rest`）。REST 挂官方 `rest_router`：`POST .../rest/message:send`、`POST .../rest/message:stream`、`GET .../rest/tasks/{id}`、`GET .../rest/tasks`、`POST .../rest/tasks/{id}`（`:cancel`/`:subscribe` 动作）等，另有 `/{tenant}/...` 路径别名（租户字段不隔离任务）；push 存储未配置、无扩展卡片来源。
- 对外入口的 `SendMessage` / `SendStreamingMessage` 若 `params.metadata` 里没有 `iris.mcp`，自动注入 boxes 的 `McpConfig`（`http://localhost/tenants/<tenant>/mcp` 加 `boxes.sock`）；调用方自带 `iris.mcp` 时以调用方为准。本机入口不做这个注入（本机客户端自己带）。REST 请求不会被注入（无 JSON-RPC `method` 字段）。
- `/agents/{id}/{*rest}` 只是分发：剩余路径原样交给该卡片自己的官方 `jsonrpc_router`、`rest_router` 与 `agent_card_router`，不重写协议层。
- 新建/覆盖卡片时连接卡片自带 `mcp`（`InferAgent.mcp`）；连接或列工具失败使建卡失败，`/cards` 返回 400（`CardError::Invalid`），卡片不落库也不进内存。

### 3.2 各本机 MCP 服务

都是 Unix 域套接字上的 Streamable HTTP MCP，协议路径固定 `/mcp`，套接字 `0660`：

| 服务 | 端点 | 套接字 | 工具面 |
| --- | --- | --- | --- |
| `boxes` | `/tenants/{tenant}/mcp`（租户在 URL 路径里区分，每个请求按 uid 校验） | `IRIS_BOXES__SOCKET_PATH`（默认 `~/.agents/boxes.sock`；`SOCKET_DIR` 换目录） | `shell`、`fs_read`、`fs_write`、`fs_list`、`fs_stat`、`fs_mkdir`、`fs_remove`、`fs_edit` |
| `skill` | 读端点 | `IRIS_SKILL__SOCKET`（读） | `skills_list`、`skill_load`、`skill_read`、`skill_validate` |
| `skill` | 写端点 | 读端点路径加 `.write` | 读端点工具加 `skill_create`、`skill_write`、`skill_write_file` |
| `skill` | dangerous 端点（`IRIS_SKILL__DANGEROUS`，默认不绑） | 读端点路径加 `.dangerous` | 再加 `skill_delete` |
| `khala` | 读端点 | `IRIS_KHALA__SOCKET`（默认 `~/.agents/khala.sock`） | `list_graphs`、`get_graph`、`graph_tree`、`get_node`、`graph_context`、`graph_ready`、`graph_log`、`graph_stats`、经验与方法查询 |
| `khala` | 写端点 | 读端点路径加 `.write` | 图编辑（`create_graph`、`add_node`、`link_nodes`、`claim_node`、`submit_node`、`fail_node`、`cancel_node`、`retry_node` 等）、运行控制（`run_graph`、`step_graph`、`pause_graph`、`finish_graph`、`accept_graph`）、经验与方法写入 |
| `khala` | 节点端点（每尝试一个） | `IRIS_KHALA__NODE_SOCKET_DIR`；没设时用 `<db_dir>/node-sockets`，irisOS 部署为 `/run/iris/sockets/khala-nodes` | 只服务本次节点尝试的写入 |
| `irish` | 本机 shell MCP，`::` 时懒启动 | `<HOST__SOCKET_DIR>/irish-<随机>/<随机>.sock`，专用子目录 `2710+setgid`、套接字 `0660`；回退到 `$XDG_RUNTIME_DIR/iris` 或临时目录时收紧为 `0700` / `0600` | `shell`，直接在当前交互 shell 实例上执行 |

## 4. 一次对话的时序

### 4.1 irish 的 `:`（沙盒）

```mermaid
sequenceDiagram
    participant U as 用户终端
    participant I as irish 交互 shell
    participant N as infer 本机 UDS 入口
    participant B as boxes MCP
    participant P as rootless Podman
    participant M as 模型提供方

    U->>I: 行首冒号输入，例如 ": 看看这个报错"
    Note over I: route() 判为 Guide::Sandbox，其余行原样交给 shell
    I->>N: 经 A2A 套接字取根卡片 /.well-known/agent-card.json
    N-->>I: 默认卡片 iris
    I->>N: SendStreamingMessage，params.metadata.iris.mcp 是 boxes 的 McpConfig
    N->>N: 按主体（连接方 uid）+ 卡片 + contextId 取或建会话
    loop 推理与工具循环，不设步数上限，只做 CancelTask
        N->>M: 上下文与工具定义
        M-->>N: 文本增量或工具调用
        N-->>I: SSE 转发任务状态与产物增量
        N->>B: MCP tools/call，经 boxes.sock 调 /tenants/iris/mcp
        B->>P: 在租户容器里执行 shell 或 fs_*
        P-->>B: 输出
        B-->>N: 工具结果，写回上下文
    end
    N-->>I: 终态事件 completed
    N->>N: 会话落 infer.db，答案先发、落库后置
    I-->>U: 打印答案块并回到提示符
```

`irish` 自己不跑模型、不持密钥；模型与工具的装配在 `infer` 那侧，但本轮工具由 `irish` 按引导符以 `iris.mcp` 提供。`Ctrl-C` 发 `CancelTask`。

**与 `::`（本机 shell MCP）的差异**：`::` 同样走 `infer` 的同一张根卡片与同一个本机 UDS，唯一的区别是 `iris.mcp` 指向 `irish` 自己懒启动的本机 shell MCP（随机 UDS），工具是直接在当前交互 shell 实例上跑的 `shell`，所以 `cd`、环境变量等状态保留，命令输出与模型文字按时间顺序穿插打印在同一个终端。风险更高（模型直接动本机 shell），回退到私有目录时会提示跨 UID 不可用。

**与 khala 节点 A2A 的差异**：khala 每个节点尝试也走 `infer` 的本机 UDS，但 `iris.mcp` 指向本次尝试自己的一次性节点端点（`khala-nodes` 下的随机套接字，路径即凭据），metadata 里带 `khala.node_id`、`khala.attempt`、`khala.agent_id`、`khala.role` 等非敏感谱系信息；图 id 是写凭据，**不**写进 A2A metadata 与消息。节点任务失败才重试（`IRIS_KHALA__RETRIES`，总尝试 `retries + 1`），结果写回图而不是回给终端。

### 4.2 外部 HTTP 客户端

```mermaid
sequenceDiagram
    participant C as 外部 HTTP 客户端
    participant H as infer 对外 HTTP 入口
    participant R as cards_db
    participant B as boxes MCP
    participant M as 模型提供方

    C->>H: GET /cards，带 Authorization Bearer token
    H->>H: 校验 token，算出主体（token 摘要）
    alt token 缺失或不匹配
        H-->>C: 401，附 WWW-Authenticate Bearer
    else 通过
        H->>R: 读卡片库
        R-->>H: 卡片数组
        H-->>C: 200 卡片列表
    end
    C->>H: POST /cards 新建智能体
    H->>R: 写入 cards_db
    H-->>C: 201 新卡片
    C->>H: POST /agents/{id}/jsonrpc，请求没带 iris.mcp
    H->>H: guard 注入 boxes 的 McpConfig（socket 与 tenant 来自配置）
    H->>H: /agents/{id}/{*rest} 交给该卡片的 jsonrpc_router
    H->>B: MCP tools/call，经 boxes.sock
    B-->>H: 工具结果
    H->>M: 推理请求
    M-->>H: 流式回答
    H-->>C: SSE 或终态 Task
```

Bearer token 是一道门，不是沙箱：拿到 token 就等价于能以 `iris-infer` 身份出网并带任意请求头。

## 5. 卡片生命周期

卡片就是智能体定义，字段与 `IRIS_INFER__AGENTS` 的元素一致：`id`、`name`、`description`、`version`、`model`、`system_prompt`、`temperature`、`allow_self`、`default`、`mcp`（卡片自带的 `McpConfig` 数组，建卡时连接并追加在全局 `default_mcp` 之后，失败使建卡失败）。

```mermaid
flowchart LR
    env["IRIS_INFER__AGENTS：JSON 种子"] --> open["Registry::open"]
    db["cards_db：SQLite"] --> open
    open -->|"库里缺该 id 才补种"| reg["内存卡片注册表"]
    open -->|"已有卡片以库里为准"| reg
    reg -->|"增删改落盘"| db
    http["对外 HTTP 入口 /cards"] -->|"GET 与 POST"| reg
    http -->|"PUT /cards/{id}"| reg
    http -->|"DELETE /cards/{id}"| reg
    reg -->|"每次请求现查，改删立即生效"| dispatch["agents_router：/agents/{id}/{*rest}"]
    dispatch --> jr["该卡片自己的 jsonrpc_router"]
    dispatch --> rs["该卡片自己的 rest_router"]
    dispatch --> ac["该卡片自己的 agent_card_router"]
    jr --> ep["/agents/{id}/jsonrpc"]
    rs --> rep["/agents/{id}/rest"]
    ac --> card["/agents/{id}/.well-known/agent-card.json"]
    root["/.well-known/agent-card.json"] -->|"指向 default 卡片"| card
```

- 启动时允许一张卡片都没有；`IRIS_INFER__AGENTS` 只是种子，之后以库里的卡片为准。
- 每张卡片一套独立的 `DefaultRequestHandler` 与按卡片实例隔离的 `SqliteTaskStore`（任务库默认与 `cards_db` 同目录的 `tasks.db`，重启后同主体仍能查到）；改或删卡片立即生效，覆盖/删除后新卡片实例看不到旧实例的任务记录，孤立的旧记录在下次启动装载时清理；会话上下文仍在 `infer.db`。
- 状态码：200/201/204/400/404/409。冲突包括 id 重复与多个默认卡片。
- 有效工具 = 智能体默认 MCP 工具（`IRIS_INFER__DEFAULT_MCP`）+ 卡片自带 `mcp` 工具 + 自调用工具（`allow_self` 时）+ 本次请求 `iris.mcp` 的工具；重名不静默取舍，本轮以 `FAILED` 结束。

## 6. irisOS 首次启动 provisioning

`provision.sh` 以 root 在已启动的 irisOS 上运行，幂等可重跑；它把 `irisos.toml` 渲染成 systemd drop-in 与 irish 的 profile 脚本，并写机器本地内容（加密凭证、主用户、共享目录）。

```mermaid
flowchart TD
    start["sudo /usr/libexec/irisos/provision.sh"] --> cfg["prepare_config：取 --config-file、/etc/irisos/irisos.toml 或镜像内置副本，剥离 api_key 后落盘 0600"]
    cfg --> shells["ensure_shells_entry：/etc/shells 加 /usr/bin/irish"]
    shells --> primary["ensure_primary_user 与 ensure_primary_agents_dir：建主用户 iris，登录 shell 用 irish，建 ~/.agents，补 subuid/subgid"]
    primary --> dirs["ensure_sysusers_and_dirs：systemd-sysusers，加 iris-services 组，建 /run/iris/sockets 3775 与 /var/lib/iris/credstore 0700"]
    dirs --> nodes["ensure_khala_node_socket_dir：建 /run/iris/sockets/khala-nodes 为 2710"]
    nodes --> bg["ensure_breakglass_user 与 ensure_root_shell"]
    bg --> ssh{"给了 --ssh-key-file 吗"}
    ssh -->|"是"| key["把公钥写进 iris 与 iris-admin 的 authorized_keys"]
    ssh -->|"否"| legacy
    key --> legacy["cleanup_legacy_a2a_files：删旧版 token、env 与 profile 脚本"]
    legacy --> dropins["write_infer_dropins 与 write_boxes_tenant_dropin：调 render-config.py 渲染各单元 10-config.conf 与 60-iris-irish.sh，写 10-user-manager.conf"]
    dropins --> enable["enable_linger_and_user_services：enable-linger，起 user@uid，daemon-reload 后启用 podman.socket、iris-skill、iris-khala、iris-boxes"]
    enable --> cred["inject_api_key：systemd-creds encrypt 写密文，或保留已有密文"]
    cred --> restart["systemctl restart iris-infer.service"]
    restart --> verify["print_verification：打印验收命令"]
```

- 顺序是有讲究的：旧版文件先清掉，drop-in 在 `enable --now` 之前落盘并 reload（否则 boxes 读不到 `IRIS_BOXES__TENANTS`），密钥最后注入并重启 infer（此时 drop-in 已生效）。
- 首次启动在注入凭证前，`iris-infer.service` 会因 `LoadCredentialEncrypted` 找不到密文而启动失败（systemd 按启动限制重试后停止，不损坏系统）；写完密文并重启后即正常 active。
- 没有 `irisos.toml` 时退回单元内置默认值，`write_boxes_tenant_dropin` 会兜底写 `10-tenants.conf`（把主用户租户授权给主用户与 `iris-infer` 两个 uid）。
- 有失败项时脚本以退出码 1 结束，不假阳性。`--config-file`、`--api-key-file`、`--ssh-key-file` 都可重复使用，再次提供 `--api-key-file` 即轮换密钥。
- `render-config.py` 在渲染与 `--strip-secrets` 共用的校验里拒绝：非法租户 id、越界 uid、命名 provider 名字不在 `[a-z0-9_-]+` 或含 `__`、`providers.*.api_key`、`infer.default_mcp` 与卡片 `mcp` 里的 `authorization`/`headers`（及 `command`/`args`/`env`/`cwd`）。

## 7. 安全边界与不变量

1. **密钥不是配置**。环境变量里只有变量名或路径（`api_key_env`、`api_key_file`、`%d/iris-infer-api-key`）；provider API key 只以 systemd 加密凭证形式存在 `/var/lib/iris/credstore/iris-infer-api-key`（`root:root` `0600`，`/var` 不随 bootc rollback 回滚），明文只出现在 `iris-infer.service` 的 `$CREDENTIALS_DIRECTORY` 内。对外 HTTP 的 Bearer token 也只从 `token_file` 读。渲染器直接拒绝任何要写进镜像与 drop-in 的字面凭据。
2. **infer 入口即进程身份**。`infer` 不设 MCP 白名单、不做入口形状限制、只接受 HTTP MCP（不启动任何子进程）；能连上任一入口的调用方就等同于 `iris-infer` 进程本身，可以按请求指定任意 HTTP MCP（任意 host、任意请求头），也就是能出网。套接字权限与（对外 HTTP 的）Bearer token 是唯一的边界，所以不要把 infer 暴露给不受信任的调用方。
3. **主体按入口的可信来源算**。本机 UDS 的主体是连接方 `SO_PEERCRED` 的 uid，对外 HTTP 是 token 摘要；客户端自己送的同类头在转发前被清掉，伪造不了。会话按「主体 + 智能体 + 上下文」隔离，不同主体拿不到对方的会话与任务，也取消不了对方的任务，不能拿别人的任务当父任务。
4. **boxes 租户按 `SO_PEERCRED`**。租户既是命名空间也是授权边界：守护进程每个请求按连接方 uid 校验路径里的租户，默认只允许自身 uid，跨 UID 接入必须把对端 uid 写进 `IRIS_BOXES__TENANTS`。
5. **khala 图 id 持有即写**。图 id 不可枚举但读端点（`list_graphs`、`get_graph` 等）会列出它，所以能访问读端点就等于能写图；分享读端点或图 id 时按读写同一凭据处理，也不要写进可读库（方法 `source_runs` 已在读端点遮蔽，经验文本没有自动屏蔽）。
6. **rootless Podman 是共享内核隔离**。boxes 每租户一容器、`NetworkMode=none`、只读根文件系统、不设内存/CPU/pids 配额；它是同一内核上的进程与文件系统隔离，不是虚拟机隔离。租户的过度请求要靠框外手段（工作目录配额、microVM）解决，不在当前范围内。
7. **不设推理硬上限，只做取消**。没有步数、回合数、深度、上下文窗口、token 预算、单任务超时之类的硬上限；只有显式 `CancelTask`，且流被调用方端掉等价于取消。终态任务记录保留 256 条只是回收保留，不是上限。
8. **答案先发，落库后置**。落库失败只在 stderr 告警，不抹掉已经算出来的答案。
9. **配置只从环境变量读，套接字权限不配置**。每个 crate 自己定义并读 `IRIS_<CRATE>__*`；套接字固定 `0660`、属组继承父目录 setgid。

## 8. Windows 桌面端（iris-app）与本机原生后端

`iris-app/` 是独立的 Cargo 工作区（lib `iris_app` + bin `iris-app`），基于 GPUI Kit 1.0 的
Windows 10+ 桌面应用；它复用 `core` 的 A2A/MCP 客户端（`core` 以 `default-features = false`
关闭 `store`，并用 `cfg(unix)` 排除 daemon/safe_fs/shell），不另写一套客户端。

infer / boxes / khala 与桌面端同样走本机原生编译，不在 WSL 里运行：应用启动时把三个
二进制当普通子进程拉起（`<bin> serve`，配置只走 `IRIS_*` 环境变量），通过回环 TCP +
Bearer 凭据连接；配置指纹没变且服务已在跑时直接复用，不重启。跨发行版或跨平台的差别
只落在 boxes 的引擎接线上（套接字或命令行）。

```mermaid
flowchart TB
    subgraph host["本机（Windows 10+ / Linux）"]
        app["iris-app.exe：GPUI Kit 界面（对话/智能体/图谱/沙盒/设置）"]
        worker["worker 线程：tokio 运行时 + 客户端"]
        app --- worker
        infer["infer（回环 HTTP + 内部 UDS）"]
        boxes["boxes（UDS + HTTP 回环多租户/沙箱管理 + Bearer）"]
        khala["khala（UDS 读/写 + HTTP 回环读/写 + Bearer）"]
        worker -->|"回环端口 infer A2A + /cards"| infer
        worker -->|"khala MCP + Bearer"| khala
        worker -->|"boxes MCP + Bearer"| boxes
        infer -->|"UDS A2A"| khala
        infer -->|"注入 boxes 工具（UDS MCP）"| boxes
    end
    engine["容器引擎：套接字（unix:// / npipe://）或命令行（podman / docker / wsl -d <发行版> -u iris podman）"]
    boxes --> engine
```

- 入口仍然只有回环 TCP + Bearer：`khala` 的读/写监听（`IRIS_KHALA__HTTP__LISTEN` /
  `HTTP__WRITE_LISTEN` + 各自 token 文件）与 `boxes` 的对外 HTTP 监听
  （`IRIS_BOXES__HTTP__LISTEN` / `HTTP__TENANT` / `HTTP__TENANTS` /
  `HTTP__ALLOW_ALL_TENANTS` / `HTTP__TOKEN_FILE`）是可选变量；irisOS 默认只开 UDS 时
  不受影响。本机的 `infer` 仍通过 UDS 连 `boxes`（同 UID，租户授权按默认规则放行）。
- 多沙箱：桌面端给 `boxes` 开 `HTTP__ALLOW_ALL_TENANTS=true`（仍由 Bearer 凭据保护），
  `boxes` 对外 HTTP 有 `GET/POST /sandboxes` 与 `DELETE /sandboxes/{tenant}`；
  `iris-app` 沙盒面板左侧列出沙箱（运行状态）、可新建/切换/删除（删除弹确认框），
  每个沙箱对应一个租户工作目录与一个容器；`iris.mcp` 里的 boxes 端点指向当前沙箱。
- 密钥边界：模型 API key 写进状态目录（`<数据目录>/backend/`）下 0600 的
  `provider.key`；四个 token 由桌面端生成（0600）并只把路径写进环境变量，进程内只存在
  内存。`settings.json` 只保存非敏感配置，`Connection`/`Endpoint` 的 `Debug` 脱敏。
- boxes 引擎接线二选一：`IRIS_BOXES__ENGINE_ENDPOINT`（套接字 `unix://` / `npipe://` /
  `ssh://`，走 bollard）或 `IRIS_BOXES__ENGINE_CLI`（命令行，如 `podman`、`docker`、
  `wsl -d iris-app -u iris podman`，由 boxes 自己调 CLI 并解析输出）；`IRIS_BOXES__ENGINE`
  决定是否探测引擎种类，Docker 引擎自动省掉 Podman 专属的 `keep-id` 与 SELinux `:Z`。
  `IRIS_BOXES__UPSTREAM__URL` + `TOKEN_FILE` + `TENANT` 是上游 boxes MCP 转发模式
  （只服务上游那个租户，irisOS 侧用）。
- 设置是多层菜单（GPUI Kit `Settings`：分组 -> 页面 -> 设置组）：沙盒引擎（套接字或
  命令行 + 默认租户 + 保存并连接/停止本机后端）、模型、WSL2 工具、外观、本机工具、关于。
  WSL2 工具是与 boxes 无关的独立小工具：联网部署 WSL2 + AlmaLinux 10 官方 WSL 镜像
  （校验 SHA-256）+ podman + `iris` 用户（rootless podman 需要 subuid/subgid）；装好后
  把 boxes 引擎命令行填成 `wsl -d <发行版> -u iris podman` 即可。
- 本机 shell MCP（设置里默认关闭）：桌面端在随机端口 + 随机令牌上暴露 `shell` 工具，
  在聊天请求的 `iris.mcp` 里连同 boxes 一起交给 infer（同机，直接绑 127.0.0.1）。
- 还差的一步：`crates/infer`、`crates/khala`、`crates/boxes` 目前依赖 Unix 域套接字、
  uid 授权与 `openat2` 安全文件操作，尚未移植到 Windows；桌面端已按「同机原生进程」
  的形态拉起并连接，等这三个 crate 走原生 Windows 构建后整条链路可用。
- 详细构建与测试见 [`iris-app/README.md`](../../iris-app/README.md)、
  [`docs/guide/iris-app.md`](../guide/iris-app.md)、
  [`docs/plan/iris-app.md`](../plan/iris-app.md)。

## 9. 相关文档

| 文档 | 内容 |
| --- | --- |
| [`README.md`](../../README.md) | 工作区结构、七个 crate 的职责、配置前缀、服务套接字与跨 UID 接入、图 id 是写凭据 |
| [`docs/guide/infer.md`](../guide/infer.md) | infer 用户指南：路由与两个绑定、卡片与 `mcp`、会话与任务、工具合并、boxes 注入、已知边界 |
| [`docs/design/threat-model.md`](threat-model.md) | 威胁模型：资产、信任边界、残余风险与验证方式 |
| [`docs/design/config.md`](config.md) | 配置契约：环境变量命名规则、各进程变量表、systemd 写法、渲染器校验 |
| [`docs/guide/khala.md`](../guide/khala.md) | khala 用户指南：配置、MCP 端点与工具、节点 A2A、存储恢复、示例 |
| [`docs/guide/irish.md`](../guide/irish.md) | irish 用户指南：命令行参数、输入路由、AI 对话、`::` 本机 shell MCP、登录 shell 集成 |
| [`docs/guide/irisos.md`](../guide/irisos.md) | irisOS 部署指南 |
| [`docs/plan/final-state.md`](../plan/final-state.md) | 终态目标、不变量、各子系统的「已有 / 还差什么 / 验收方式」 |
| [`docs/plan/khala.md`](../plan/khala.md) | 多图守护进程与 MCP 接口计划（早期草案） |
| [`docs/audit/current-version.md`](../audit/current-version.md) | 当前版本审计与修复记录 |
| [`docs/audit/tui-interleave.md`](../audit/tui-interleave.md) | TUI 输出穿插审计 |
| [`docs/design/khala-concepts.md`](khala-concepts.md) | 从同名 khala 项目合并的概念（共享经验库） |
| [`docs/research/overview.md`](../research/overview.md) | 决策记录总览，含 2026-12-15 的关键决定 |
| [`irisos/README.md`](../../irisos/README.md) | 镜像打包、首次启动 provisioning、跨 UID 通道、密钥注入与轮换、验收清单 |
| [`crates/boxes/README.md`](../../crates/boxes/README.md) | boxes 的配置与接口 |
| [`crates/skill/README.md`](../../crates/skill/README.md) | skill 的配置与接口 |
| [`crates/e2e/README.md`](../../crates/e2e/README.md) | 跨服务端到端测试场景与夹具 |
| [`.agents/skills/irisos-build/SKILL.md`](../../.agents/skills/irisos-build/SKILL.md) | 用 `irisos.toml` 构建 irisOS 镜像的 skill |
| [`iris-app/README.md`](../../iris-app/README.md) | Windows 桌面智能体 `iris-app` 的架构、构建（本机原生后端）、安全边界与测试 |
| [`docs/guide/iris-app.md`](../guide/iris-app.md) | iris-app 用户指南：设置、五个视图、boxes 引擎接线、WSL2 工具、排错 |
| [`docs/plan/iris-app.md`](../plan/iris-app.md) | iris-app 终态目标、已有与还差、构建所需条件 |
| [`.agents/skills/gpui-kit/SKILL.md`](../../.agents/skills/gpui-kit/SKILL.md) | GPUI Kit 编码指南（组件、状态、测试）与设计指南技能入口 |
