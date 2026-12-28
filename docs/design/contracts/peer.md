> 性质：技术契约与接口细节参考（非 PRD）。产品需求以 `docs/prd/peer.md` 为准；本文件承接原 PRD 中迁移出来的全部技术实现细节（监听器与路由表、线格式与密码学协议、存储表结构、接口与配置字段、依赖选型与验收基线）。与代码现状冲突时，以代码和最新审计为准。
>
> 本文件由原 `docs/prd/peer.md` 拆分而来：产品需求留在 `docs/prd/peer.md`，技术契约与接口实现细节原样保留于本文件。
# A2A 对端协作与互信契约（peer 技术细节）

> 适用范围：桌面 `app`（`crates/desktop`）的对端监听、局域网发现、PIN 配对、设备互信与解绑，以及 `infer` 对外部调用方的受控接入接缝。
> 本文件描述**目标终态契约**，不拆简化版 v1。除明确标注「当前已实现」的条目外，其余条目均为待实现目标；实现落地时同步更新「当前实现基线」与契约测试。
> 相关契约：`docs/prd/components.md`（跨组件口径）、`docs/prd/infer.md`（A2A / 主体 / `delegate`）、`docs/prd/iris-app.md`（宿主装配与界面）。

## 1. 目标与硬边界

1. **两个 Iris App 通过标准 A2A 互相调用**：配对后，远端对端可以调用本机授权的共享卡片，会话上下文、任务、流式与取消由本机 `infer` 处理。
2. **本地 UI 与局域网对端严格分离**：本机回环端口永不对外绑定；局域网流量只进独立的对端 HTTPS 端口。
3. **配对准入由被配对方的开关决定**：每台设备有独立的「允许局域网直接配对（免 PIN）」开关 `peer.open_pairing`（默认 `false`）。开关关闭时新配对一律走 6 位 PIN；开关打开时允许局域网客户端免 PIN 直接配对。该开关**只决定新配对怎么准入**，不影响已经配对好的设备。
4. **引荐与一键导入永不绕过目标 PIN**：通过对方对端列表发现新设备、批量导入或批量连接时，目标设备仍按它自己当时的 `open_pairing` 开关执行准入；目标没开免密开关就必须逐个完成 PIN 验证，任何第三方引荐都不能代替 PIN。
5. **未配对不可调用业务与引荐**：除公开的极简设备描述与严格限速的配对路由外，所有对端业务路由与对端引荐列表路由都要求已配对 Bearer 凭据；配对也不自动获得本机管理权。
6. **对端永不获得管理面**：对端端口不挂载 `/cards`、`/provider`、宿主 `/api/*`、`/api/mcp`、khala / boxes / skill 的任何路由。
7. **对端凭据不等于任意 MCP 注入权**：对端网关剥掉外部请求中的 `iris.mcp` 与 `iris.parent_task_id`，工具由服务端按对端策略注入。
8. **不造轮子**：A2A 协议、卡片解析与客户端用 `a2a-lf` / `a2a-server-lf` / `a2a-client-lf` 和 `core::a2a`；TLS 服务用 `a2a-server-lf::tls` 重导出的 `axum-server` + `rustls`；PIN 密钥协商用成熟 PAKE crate（优先评估 SPAKE2 实现 `spake2`），发现用 mDNS/DNS-SD（优先评估 `mdns-sd`），引荐发现与 X25519 握手用 serde + 成熟密钥库；不手写广播协议、椭圆曲线或 A2A 传输。

## 2. 监听器与路由契约

### 2.1 两个监听器

| 监听器 | 默认绑定 | 传输 | 用途 |
| --- | --- | --- | --- |
| 本地 UI 监听器（现有宿主总路由） | `127.0.0.1:0`（随机端口） | 明文 HTTP（仅回环） | 前端静态文件、`/api/*`、`/api/mcp`、`/infer/*`、`/khala/*`、`/boxes/*`、`/skill/*` |
| 对端监听器（本契约新增） | `0.0.0.0:47620`（`peer.listen` 可配；首选端口被占时回落端口 `0` 并在界面显示实际端口） | HTTPS（自签证书，rustls） | 配对路由、对端公开描述、受保护的卡片目录与 A2A 路由 |

- `host::run` / 桌面启动必须拒绝把本地 UI 监听器绑到非回环地址（包括 `IRIS_APP__LISTEN=0.0.0.0`）；非回环地址直接报错。对端监听只能使用本节的 `peer_router`。
- 本地 `/api/*` 维持单用户回环信任、不要求 Bearer（现状不变），但统一加两层防护：
  1. 校验请求 `Host` 仅为 `127.0.0.1`、`localhost` 或 `[::1]`（含端口），拒绝 DNS rebinding。
  2. **CSRF / 跨站简单请求防护**：所有非 GET 的 `/api/*` 请求必须带 `Content-Type: application/json`（缺了或 `text/plain`/`form-urlencoded` 一律返回 `415`），且若存在 `Origin` 头必须与本回环源（`http://127.0.0.1:<本地端口>` 或 `http://localhost:<本地端口>`）完全一致，若存在 `Sec-Fetch-Site` 头且值为 `cross-site` 直接返回 `403`（不依赖预检 CORS 才生效）。
  - `/api/mcp` 不走这条 JSON Content-Type 规则（它是 rmcp 自己的 JSON-RPC Content-Type），维持独立 Bearer 校验与作用域校验。
- 对端监听器用 `a2a_server::tls::axum_server` 与 `a2a_server::tls::rustls` 起 HTTPS；`peer.enabled=false` 时不绑对端端口、不广播 mDNS。开启/关闭与改端口立即重建监听器，无需重启进程。

### 2.2 对端监听器路由表

| 方法 | 路径 | 鉴权 | 说明 |
| --- | --- | --- | --- |
| GET | `/healthz` | 无 | 只返回 `"ok"`，不含设备信息 |
| GET | `/.well-known/iris-peer` | 无 | 极简公开描述：`{"v":1,"peer_id":string,"name":string,"identity_pubkey":string,"pairing":true,"open_pair":bool,"public_base":string}`；`open_pair` 等于当前 `peer.open_pairing`；`public_base` 为本端规范化对端 HTTPS 基址；不含模型、卡片或 token |
| POST | `/pair/start` | 无（限速） | 发起配对；按 **B 当时的 `peer.open_pairing`** 决定本次会话 `mode` 为 `"open"` 或 `"pin"`，在响应中写明 |
| POST | `/pair/pake1` | 无（限速 + PIN 会话状态） | 仅 `mode="pin"`：A 提交一次 SPAKE2 尝试（带 `attempt` 序号） |
| POST | `/pair/finish` | 无（限速 + 会话状态） | 完成配对（PIN 与 open 两种模式请求/响应字段见 5.3/5.4） |
| POST | `/pair/cancel` | 无（限速） | body `{"pair_id":"..."}`：凭不可猜测的 128 位 `pair_id` 取消对应配对会话；不存在时也返回 `{"ok":true}`（防探测），不返回其他信息 |
| GET | `/peers/referrals` | 对端 Bearer | 返回本机已配对设备的非机密引荐列表（设备 id、名称、完整公钥、证书指纹、已知地址等），供对端发现更多设备与一键导入；**绝不含任何 token 或 ACL**（见第 7 节） |
| GET | `/.well-known/agent-card.json` | 对端 Bearer | 当前对端可见共享卡中的根卡片（优先 `iris`，否则可见卡按 id 最小者；无可见卡 404） |
| GET | `/agents` | 对端 Bearer | 返回当前对端可见共享卡的 `AgentCard[]`（按 id 排序），供统一智能体目录同步 |
| GET | `/agents/{id}/.well-known/agent-card.json` | 对端 Bearer | 指定卡片 `AgentCard`；不在共享范围或不在该对端 ACL 内一律 404 |
| ANY | `/agents/{id}/jsonrpc`、`/agents/{id}/rest/...` | 对端 Bearer | 交 infer 官方 A2A 路由处理 |

- 除上表外，对端监听器不响应任何路径（404）。未配对请求访问 `/peers/referrals` 一律 `401`（不泄露本机认识哪些设备）。
- 运行时 `public_base`（写入卡片与握手的基址）规范化规则：取 `peer.public_url`（非空时）或默认推导 `https://<默认路由出口局域网IPv4>:<对端实际端口>`（无默认路由 IP 时回落 `https://<主机名>.local:<对端实际端口>`）；必须是 `https://` 开头，**禁止** userinfo（`user:pass@`）、query、fragment，路径只允许为空或 `/`（规范化后去掉尾部 `/`，保证它是纯 origin 基址，如 `https://192.168.1.23:47620`）。
- 对端 `AgentCard` 的 `supportedInterfaces` 由代码在纯基址变量 `peer_public_base`（已去尾部 `/`）后直接拼接 `${peer_public_base}/agents/<id>/jsonrpc` 与 `${peer_public_base}/agents/<id>/rest`（例如 `https://192.168.1.23:47620/agents/iris/jsonrpc`），绝不把字符串模板里再写一遍 `https://`。不得把本地回环地址或 `/infer` 前缀写进对端卡片。
- **配对后连接对端的 URL 安全**：客户端与 `delegate` 建远端 `A2AClient` 时**不盲信** `AgentCard.supportedInterfaces` 里的 host/port——只取已验证的对端基址（`peers.base_url` 或当次成功的地址 origin）与固定卡片路径 `/agents/<id>/...` 构造基址，或者把卡片 URL 的 origin 强制替换为已验证 origin（origin 不含路径/query）后再交官方 `A2AClientFactory`；自定义 `reqwest::Client` 必须设 `.redirect(reqwest::redirect::Policy::none())`，只请求 `https://`。
- 对端 `AgentCard` 声明 HTTP Bearer 认证方案（使用 `a2a-lf` 自带的 `security_schemes` 类型）；卡片上的描述/skills 文本仍按不可信文本对待。
- 对端请求体上限沿用 `a2a-server-lf` 的 `MAX_REQUEST_BODY_BYTES`。

## 3. 设备身份、证书与持久化

### 3.1 本机身份

- 首次启动生成长期 Ed25519 设备身份密钥对（PKCS#8 DER 或原始种子格式固定其一，PRD 契约按原始 32 字节种子文件存储）和一张自签 TLS 证书（ECDSA P-256 或 Ed25519 密钥，SAN 含 `localhost`、`127.0.0.1`、`::1`、`<本机主机名>.local`；证书与身份公钥分别生成、各自稳定，不因重启更换）。
- `peer_id` = `SHA-256(原始 32 字节 Ed25519 公钥)` 的前 16 字节的小写 hex（32 个字符）。它是配对身份标识，不是密钥。
- TLS 证书指纹 = `SHA-256(证书 DER)` 的小写 hex（64 字符）。客户端固定（pin）这张证书：自定义 rustls `ServerCertVerifier` 规则为——`verify_server_cert` 校验叶子证书 SHA-256 指纹与已配对 `tls_fp` 完全一致（指纹已强绑定特定公钥证书，可不以公共 CA 链或 SAN 主机名匹配作为拒绝条件，从而允许直接用局域网 IP 连接）；同时 `verify_tls12_signature` 与 `verify_tls13_signature` **必须**用 rustls 的密码学验证函数针对叶子证书公钥做真实签名验证（绝不能直接返回 `Ok(())`），确保对端确实持有该证书私钥。
- 目录与文件权限（复用 `core` 安全文件/私有文件写入方式）：

```text
<数据目录>/peer/
  identity.seed                 0600：本机 Ed25519 身份种子（32 字节）
  tls_cert.pem                  0644：本机自签 TLS 证书
  tls_key.pem                   0600：本机 TLS 私钥
  peers.db                      0600（所在目录 0700）：已配对设备与 ACL
  tokens/<对端peer_id>.token     0600：本机主动调用该对端时要带出的 Bearer token 明文
```

- 本机**接收**对端调用的 token 在 `peers.db` 中只存 `SHA-256(token)`（32 字节 hex）；本机**主动调用**对端所需的 token 由对端生成，只能以 0600 文件保存在本机，不进 `config.json`、不进日志、不进 `Debug` 输出。
- 除文件权限位外，宿主还必须让模型运行的 `local_shell` 在 Landlock 读白名单下**无法读取** `peer/` 目录（见 `iris-app.md` 6.4），防止同 uid 子进程直接 `cat` 身份种子或 token。

### 3.2 `peers.db` 表契约

`peers` 表（SQLite，`rusqlite`，随宿主异步任务通过 `tokio::task::spawn_blocking` 或 `tokio-rusqlite` 访问，不在 async 上下文阻塞事件循环）：

| 列 | 类型 | 说明 |
| --- | --- | --- |
| `peer_id` | TEXT PK | 32 位小写 hex |
| `name` | TEXT | 对端显示名（最后一次配对/刷新时更新） |
| `identity_pubkey` | TEXT | base64 编码的 32 字节 Ed25519 公钥（完整比对，防止短 `peer_id` 碰撞冒充） |
| `tls_fp` | TEXT | 对端叶子 TLS 证书 SHA-256 指纹 hex |
| `inbound_token_hash` | TEXT | 对端调用本机时的 Bearer token 哈希 hex |
| `allowed_cards` | TEXT | JSON 数组：字符串元素为卡片 id 或 `"*"`；`"*"` 表示全部 `shared=true` 的卡；默认 `["*"]` |
| `allow_delegate` | INTEGER | 是否允许该对端的会话使用 `delegate`/`agent_list`（默认 `1`） |
| `allow_peer_relay` | INTEGER | 是否允许该对端会话 `delegate` 到第三方 `peer:...` 目标（默认 `0`） |
| `tool_policy` | TEXT | JSON 对象，格式与本地 `policy.sets` 单集完全相同：`{"工具名": "allow"\|"ask"\|"off"}` 加可选 `"*"` 默认键（用 `BTreeMap<String, PolicyValue>` 反序列化，非法值拒写）；**默认 `{"*":"off"}`（默认全关）**，主人按需把允许的工具改为 `allow`/`ask` |
| `sandbox` | TEXT | 该对端会话唯一允许使用的沙箱租户名（默认 `peer-<peer_id 前12位>`；必须通过 `validate_tenant` 且**不得为 `"default"`**，防止把主人默认沙箱授给对端） |
| `max_running_tasks` | INTEGER | 该对端主体（含其经本地 `delegate` 派生并继承该主体的子任务）的最大同时运行推理任务数，默认 `8`，必须 ≥ 1 |
| `base_url` | TEXT | 对方在握手 `/pair/start` 中自报、并经签名/transcript 绑定的对端 HTTPS 基址（规范化纯 origin，如 `https://192.168.1.23:47620`）；每次成功配对/重配时更新，mDNS 解析到同身份新端口时也可更新 |
| `addrs` | TEXT | JSON 字符串数组：本机学到的该对端其他可达地址候选（如 `"192.168.1.23:47620"`、`"bob.local:47620"`，来自握手 TCP 来源 IP+对方监听端口、`base_url` 的 host:port 与 mDNS；最多 8 个，过滤 `127.0.0.1`/`::1`）；每次成功连通后把可用地址提到最前 |
| `created_at` / `last_seen_at` | INTEGER | Unix 秒 |

- 远端卡目录缓存（对方共享了哪些 `AgentCard`）可存内存或同库 `remote_cards` 缓存表（按 `peer_id` 关联），缓存不是调用授权依据：真正调用时仍要实时过对端 ACL。
- `peers.db` 同级候选发现缓存可放内存或 `candidates` 表（存来源 `source_peer_id` 或 `"mdns"` / `"manual"`、引荐的 `addrs`、`identity_pubkey`、`tls_fp`、导入时间），仅用于界面展示待连接设备，**不是已配对凭据**；真正调用仍要求完成配对写入 `peers` 表。

## 4. 局域网发现契约

- 使用 mDNS / DNS-SD，服务类型 `_iris._tcp.local.`，实例名为 `<设备名>`（重名时由 `mdns-sd` 自动改名，不影响身份）。
- TXT 记录：`v=1`、`pid=<peer_id>`、`open_pair=<0或1>`（开关状态提示，不可信，仍以 `/pair/start` 响应的 `mode` 为准）；设备名通过 SRV/实例名给出，端口为 SRV 记录解析出的对端实际端口，地址为解析出的局域网 IPv4/IPv6 地址（跳过 Docker/Podman 网桥与纯 link-local 不可达地址，优先默认路由出口网卡地址，同时保留多网卡可用地址）。
- mDNS 的 `pid` 只是**未认证的提示**：即使两条记录 `pid` 相同，也必须以配对时 PAKE 确认过的完整 `identity_pubkey` 和 TLS 指纹为准。
- 界面「附近的 Iris」列表合并 mDNS 发现与已配对设备（已配对但当前 mDNS 不可见的显示离线/可手动刷新；已配对直连 IP 仍可按 `peers.addrs` 与 `base_url` 里的上次地址尝试连接）。
- **手动兜底**：支持手动输入 `IP:端口`（IPv6 地址必须带方括号，如 `[2001:db8::1]:47620`；也支持完整 `https://host:port`）发起配对，适配禁组播网络。mDNS TXT 的键值解析若不符合预期格式，丢弃该条 TXT 异常字段而不 panic。
- **AP 隔离提示**：若目标可解析但 TCP 连接超时/被拒，界面提示「当前 Wi-Fi 可能开启了 AP 隔离或禁组播，请检查路由器设置」，不静默重试到死。
- 不做 IP 段端口扫描，不使用自定义 UDP 广播协议。

## 5. 配对准入开关与配对协议

### 5.1 「允许局域网直接配对（免 PIN）」开关契约

- 配置位置：`config.json` 的 `peer.open_pairing`（布尔值，**默认 `false`**）。开关持久保存，重启保持，直到本机用户手动改变。
- **谁能切换**：只允许通过本机回环 API（`PUT /api/peers/open-pairing`）由界面开关操作切换；**不挂进 `settings_set` 或任何模型可用工具**，防止提示词注入让模型自己关闭配对保护或偷偷打开免密准入。`config.json` 权限与现有规则一致，且 Landlock 禁止 `local_shell` 写它。
- **生效语义（严格按本机开关，不看对方开关）**：
  - 本机 `open_pairing = false`（默认）：任何局域网设备向本机 `/pair/start` 发起配对时，本机返回 `mode="pin"`、生成 6 位 PIN 并弹窗，对方必须走完整 PIN PAKE。
  - 本机 `open_pairing = true`：任何局域网设备向本机 `/pair/start` 发起配对时，本机返回 `mode="open"`，走免 PIN 的直接握手（见 5.4），界面只显示「有设备通过直接配对加入：`<对方名>`」轻量通知（不阻塞等待点确认，否则批量组网会失去意义），用户可在通知或设备列表里事后解绑。
  - **关闭开关立即生效**：每次 `mode="open"` 会话进入 `/pair/finish` 时，B 都在持锁内重新读取当前 `open_pairing` 值；若已被关成 `false` 或会话已取消，立即拒绝（返回 `403` 或 `410`）并作废该 `pair_id`。已经配对成功的老设备**不受开关切换影响**，继续正常连接。
- **界面警示**：开关打开时，设备弹窗内常显醒目提示（warning 色，不用 emoji）：「已允许局域网免配对码直连：局域网内任何设备都能直接与你配对。组网完成后建议关闭。」；开关关闭时提示「新设备配对需要输入屏幕上的 6 位配对码」。
- **信任边界如实告知**：裸 open 握手（无 PIN、且本地事先不知道对方公钥）防被动抓包但防不了当场主动中间人；若目标公钥/证书指纹来自**已通过加密认证的引荐方**（见第 7 节），本机校验期望值后，中间人冒充目标的风险会被大幅压缩（见 5.4）。

### 5.2 PIN 模式交互顺序（A 发起、B 显示、A 输入，开关关闭时）

1. **A（发起方）**在列表点选 **B**（或手动输入地址、或经一键导入）发起配对；B 因开关关闭返回 `mode="pin"`。
2. **B（被配对那台）**的屏幕弹出配对卡片：**显示 6 位 PIN**、发起方名称（A 自报名称，标注未验证）与 A 的公钥短指纹；B 侧有「取消配对」按钮，不需要 B 输入数字。
3. 用户通过当面、电话或已有可信渠道把 B 屏幕上的 6 位数字告诉 A 侧操作者；**A 在 A 的界面输入这 6 位数字并确认**。网络协议里从不传输明文 PIN。
4. 配对成功后双方更新为「已配对」；失败时明确区分「PIN 不匹配 / 握手被篡改」「已过期」「对方已拒绝」「对方取消」。
5. 配对成功后的权限确认可在 B 的设备弹窗或对话里调整（`iris` 默认 `shared=true`，所以新配对默认可调 `iris`，其余卡默认 `shared=false`）。

### 5.3 线格式硬约定与 PIN 模式握手（两端字节级一致）

**统一编码约定（PIN 与 open 共用，不容二选一）**：

- **JSON 规范序列化**：对 `BTreeMap<String, serde_json::Value>` 用 `serde_json::to_vec` 序列化（键字典序、无多余空白、非 ASCII 字符串按 UTF-8 原字节输出）；**禁止**依赖未排序的 `HashMap` 或 `preserve_order` 下插入顺序。哈希均指该 JSON 字节串的 SHA-256 原始 32 字节摘要（`T`）。
- **Base64**：全部使用 RFC 4648 标准字母表且带 `=` 填充（`base64::engine::general_purpose::STANDARD`），不使用 URL_SAFE，不省略填充。适用字段：`identity_pubkey`、`ephem_pub_*`、`spake2_*`、`confirm_*`、`sig_*`、`enc_token_*`。
- **小写 hex**：`pair_id`（16 字节随机 → 32 字符）、`nonce_a`/`nonce_b`（各 16 字节随机 → 32 字符）、`token_*`（各 32 字节随机 → 64 字符明文 hex）。
- **AEAD 唯一固定算法**：**ChaCha20-Poly1305**（`chacha20poly1305` crate，32 字节 key、12 字节 nonce，密文格式固定为 crate 默认输出的 `ciphertext || 16字节tag` 拼接）。
  - 12 字节 nonce = `0u32.to_be_bytes()`（4 字节 `seq=0`）`|| dir`（1 字节）`|| pair_id 从 hex 解码成 16 字节后的前 7 字节`（注意是**解码后的原始字节**，不是 hex 字符串前 7 个字符）。
  - `dir` 按**该密文所在的 HTTP 传输方向**取值：随 A→B 请求发送的 `enc_token_a` 用 `0x01`，随 B→A 响应返回的 `enc_token_b` 用 `0x02`。
  - AEAD 附加认证数据 `AAD` = `T`（32 字节原始摘要）`|| [dir]`（1 字节），token 明文就是 64 字符 hex 字符串的 ASCII 字节。

**PIN 与 SPAKE2 参数**：

- PIN：用 `getrandom` 拒绝采样得到 `0..1_000_000` 均匀整数，格式化为 6 位十进制（含前导零），口令字节 = 该 6 位字符串的 ASCII 字节；绝不用 `hash(PIN)` 当凭据。
- SPAKE2 角色与身份参数：A 调 `start_a`、B 调 `start_b`。若库接收双方身份参数（如 `id_a`/`id_b`），按库的参数语义传：接收固定 `(id_a, id_b)` 的 API 两端都传 `(原始32字节公钥A, 原始32字节公钥B)`；接收 `(my_id, peer_id)` 的 API 则 A 传 `(pubA, pubB)`、B 传 `(pubB, pubA)`。若所选库版本不提供身份参数，由下面的 `sig_a`/`sig_b` 与 transcript 哈希绑定双方公钥兜底。验收必须有「同一 PIN 两端导出同一 `K`」的互操作单测。

**PIN 模式 transcript、确认码与身份签名**：

对下面 15 个键的对象做上述规范 JSON 序列化后得 `T = SHA-256`（15 键）：

```json
{
  "v": 1,
  "mode": "pin",
  "pair_id": "32hex",
  "public_base_a": "https://A地址:端口",
  "public_base_b": "https://B地址:端口",
  "name_a": "...",
  "name_b": "...",
  "identity_pubkey_a": "base64(32字节公钥)",
  "identity_pubkey_b": "base64(32字节公钥)",
  "nonce_a": "hex32",
  "nonce_b": "hex32",
  "tls_fp_a": "hex64",
  "tls_fp_b": "hex64",
  "spake2_a": "base64(M)",
  "spake2_b": "base64(N)"
}
```

- `public_base_a` / `public_base_b` 分别是 A、B 在 `/pair/start` 请求/响应里给出的规范化 `public_base`（纯 https origin），与 `tls_fp_a`/`tls_fp_b` 一起被哈希和签名绑定，B 因此知道 A 真正宣称的 HTTPS 地址与证书，不能拿真 A 公钥配假地址。
- `K` = SPAKE2 输出；`K_mac` = HKDF-SHA256(`ikm=K`, `salt=T`, `info=b"iris-pair-mac-v1"`, 32B)；`K_enc` = HKDF-SHA256(`ikm=K`, `salt=T`, `info=b"iris-pair-enc-v1"`, 32B)。
- `confirm_a` = base64(`HMAC-SHA256(K_mac, T || b"initiator-confirm")`，32B)；`confirm_b` = base64(`HMAC-SHA256(K_mac, T || b"responder-confirm")`，32B)。
- 长期身份签名（64B，base64，用 `ed25519-dalek` `verify_strict` 验证）：`sig_a` = 用 A 的 `identity.seed` 签 `b"iris-pair-pin-sig-a-v1" || T`；`sig_b` = 用 B 的 `identity.seed` 签 `b"iris-pair-pin-sig-b-v1" || T`。**PIN 与签名双重要求**：PIN 证明「知道口令的人授权配对」，签名证明「持有该身份私钥的本人才是这套地址/公钥的主人」。

**PIN 状态机（B 独立记账，绝不依赖 A 主动报告失败）**：

B 的每个 `mode="pin"` 会话在内存保存：`used_attempts`（初值 0）、`active_attempt`（初值 0）、`state`（`AwaitingPin` / `AwaitingConfirm`）、当前 attempt 缓存的 `(M, N, confirm_b, sig_b, K_enc)`（供网络重试幂等返回，不重复计数）与 `created_at`（总 TTL 120 秒）以及当前 attempt 的 `confirm_deadline`（进入 `AwaitingConfirm` 后 **30 秒**）。

1. **`POST /pair/start`**：
   - 请求（`#[serde(deny_unknown_fields)]`）：`{"v":1,"name":"A名","identity_pubkey":"base64...","tls_fp":"hex64","nonce":"hex32","public_base":"https://A..."}`。
   - B 在锁内确认当前 `open_pairing == false`（若此刻为 true 则走 5.4）：生成 `pair_id` 与 6 位 PIN，存会话（`state=AwaitingPin`、`used_attempts=0`、`active_attempt=0`），B 界面弹 PIN。
   - B 响应：`{"pair_id":"...","mode":"pin","name":"B名","identity_pubkey":"base64...","tls_fp":"hex64","nonce":"hex32","public_base":"https://B...","ttl_secs":120,"max_attempts":5}`。
   - 双方各自用公钥本地重算对方 `peer_id`（`SHA-256(原始公钥)[..16]` hex）；若请求或响应额外带了 `peer_id` 字段必须与此一致（不一致直接拒）。A 状态为 `AwaitingLocalPin` 并弹出 PIN 输入框。
2. **A 本地提交 PIN**：前端调 A 回环 `POST /api/peers/pair/{pair_id}/pin` `{"pin":"482915"}` → A 计算 SPAKE2 消息 `M`，令本次序号 `attempt = 上次已提交 attempt + 1`（首次为 1），发 `/pair/pake1`。
3. **`POST /pair/pake1`（A → B）**，请求 `{"pair_id":"...","attempt":1,"spake2_a":"base64..."}`。B 处理规则：
   - 若会话不存在/已过期/已 Burned → `410 {"error":"pair_expired_or_unknown"}`。
   - **同序号幂等重试**：若 `attempt == active_attempt` 且 `spake2_a` 与缓存的 M 字节完全相同 → 直接返回缓存的原响应（不加计数）。若序号相同但 `spake2_a` 不同 → `409 {"error":"attempt_conflict"}`。
   - **下一次新尝试**：仅当 `attempt == active_attempt + 1` 且 `used_attempts < 5` 时受理（即使当前还在 `AwaitingConfirm` 未收到上次 finish，也视为 A 放弃上次直接试下一次，自动丢弃旧 attempt 的密钥）。受理后**立即** `used_attempts += 1`、`active_attempt = attempt`：新建 SPAKE2 实例算出 `N`、`K`、`T`、`confirm_b`、`sig_b`，`state` 置为 `AwaitingConfirm` 并设 `confirm_deadline = now + 30s`；响应：
     `{"spake2_b":"base64...","confirm_b":"base64...","sig_b":"base64...","attempt":1,"attempts_remaining":4}`（`attempts_remaining = 5 - used_attempts`）。
   - 若 `attempt` 跳号或 `used_attempts >= 5`：后者把会话置 Burned 并返回 `410 {"error":"attempts_exhausted"}`，前者返回 `409 {"error":"attempt_conflict"}`。
4. **A 本地校验 `confirm_b` 与 `sig_b`**：
   - 两项都通过才发 `finish`：A 生成 `token_b_calls_a` 并用 `K_enc` 加密成 `enc_token_a`。
   - **任一不通过**：A 不发 `finish`，清零临时密钥；A 在弹窗提示「配对码错误或身份校验失败，请核对后重输」（剩余次数用响应里的 `attempts_remaining`）。若 `attempts_remaining == 0`，A 立即 best-effort 调一次对端 `POST /pair/cancel` 让 B 立刻关闭弹窗并烧毁会话；否则用户直接在原弹窗输入新 PIN 即可重试（回到第 2 步发 `attempt+1` 的 `pake1`）。
   - **B 侧兜底**：若 `AwaitingConfirm` 超过 30 秒没收到有效 `finish`（例如 A 校验失败后不再发送或断网），B 自动作废当前 attempt 密钥并退回 `AwaitingPin`；若此时 `used_attempts >= 5` 则把会话 Burned 并关闭 B 的 PIN 弹窗。这样 B 的计数与弹窗状态不依赖 A 的配合也必然收敛。
5. **`POST /pair/finish`（A → B）**：请求 `{"pair_id":"...","attempt":1,"confirm_a":"base64...","sig_a":"base64...","enc_token_a":"base64..."}`。
   - B 校验会话处于 `AwaitingConfirm` 且 `attempt == active_attempt`（不符按状态返回 `409` 或 `410`）；常量时间比较 `confirm_a` 并用 `identity_pubkey_a` 验 `sig_a`（`verify_strict`）和解密 `enc_token_a` 校验 64 位 hex：
     - **失败**：销毁当前 attempt 的 `K_enc`；若 `used_attempts >= 5` 则置 Burned 并返回 `410 {"error":"attempts_exhausted"}`；否则退回 `AwaitingPin` 并返回 `400 {"error":"pin_mismatch_or_bad_sig","attempts_remaining":5-used_attempts}`。
     - **通过**：进入 5.5 通用 token 落盘流程。

### 5.4 直接配对（open，免 PIN）模式握手消息

前提：B 在 `/pair/start` 时锁内读 `open_pairing == true`（客户端 `open_pair` 提示只作参考，以 `mode` 响应为准）。**无 PIN、不弹 PIN 输入框、不调 `/pair/pake1`**。

- 双方各生成一次性 X25519 密钥对 `(ephem_priv_*, ephem_pub_*)`（私钥 32 字节，用完 `zeroize`）。
- **`POST /pair/start`（A → B）**：
  - 请求比 PIN 模式多一个 `ephem_pub_a` 字段（同样 `deny_unknown_fields`）：`{"v":1,"name":...,"identity_pubkey":...,"tls_fp":...,"nonce":"hex32","public_base":"https://A...","ephem_pub_a":"base64(32字节)"}`。
  - B 存会话 `mode="open"`、`state=OpenPending`（不生成 PIN，只在 B 界面通知区记一条「`<A 自报名>` 正在请求直接配对」），响应：`{"pair_id":"...","mode":"open","name":"B名","identity_pubkey":"base64...","tls_fp":"hex64","nonce":"hex32","public_base":"https://B...","ephem_pub_b":"base64...","ttl_secs":120}`。
  - **A 本地预检**：由 `identity_pubkey_b` 重算 `peer_id`；若目标来自引荐（带期望 `expected_identity_pubkey` / `expected_tls_fp`），必须严格相等，不等立即中止不发 `finish`（提示改用 PIN 核对）。手动单台且非批量：A 弹「直接配对（无需配对码）」按钮，用户点后调本机回环 `/pair/{pair_id}/confirm-direct` 继续；批量连接场景已做过整批确认，不再逐台弹窗。
- **open transcript、ECDH 与签名**：
  - 对下面 15 个键的对象做规范 JSON 序列化得 `T_open = SHA-256`：
    ```json
    {
      "v": 1,
      "mode": "open",
      "pair_id": "32hex",
      "public_base_a": "https://A地址:端口",
      "public_base_b": "https://B地址:端口",
      "name_a": "...",
      "name_b": "...",
      "identity_pubkey_a": "base64...",
      "identity_pubkey_b": "base64...",
      "nonce_a": "hex32",
      "nonce_b": "hex32",
      "tls_fp_a": "hex64",
      "tls_fp_b": "hex64",
      "ephem_pub_a": "base64...",
      "ephem_pub_b": "base64..."
    }
    ```
  - ECDH：`S = X25519(ephem_priv, 对方 ephem_pub)`，**必须 `was_contributory()` 为真**（非全零），否则中止。`K_enc` = HKDF-SHA256(`ikm=S`, `salt=T_open`, `info=b"iris-open-pair-enc-v1"`, 32B)。
  - 身份签名：`sig_a` = base64(Ed25519 签 `b"iris-pair-open-sig-a-v1" || T_open`)；`sig_b` = base64(Ed25519 签 `b"iris-pair-open-sig-b-v1" || T_open`)。AEAD 的 nonce 与 `AAD` 规则与 5.3 完全相同（只是 `T` 换成 `T_open`）。
- **`POST /pair/finish`（A → B）**：
  - 请求：`{"pair_id":"...","sig_a":"base64...","enc_token_a":"base64..."}`（`enc_token_a` 用本次 `K_enc` 加密 `token_b_calls_a`）。
  - B 锁内重查 `open_pairing == true`（已关则作废会话并返回 `403 {"error":"open_pairing_disabled"}`）→ 验 `sig_a`（`verify_strict`）与解 `enc_token_a`（失败返回 `400 {"error":"handshake_verification_failed"}`，不泄露细节，计入来源失败退避）→ 生成 `token_a_calls_b`、算 `enc_token_b`、本地事务落盘后返回 `{"ok":true,"sig_b":"base64...","enc_token_b":"base64..."}`。
  - A 收到响应后用 `identity_pubkey_b` 验 `sig_b`、解 `enc_token_b` 并校验 64 位 hex，且核对当前 HTTPS 服务端实际叶子证书指纹等于 transcript 中绑定的 `tls_fp_b`（有引荐期望指纹时也一致），全部通过后完成 A 侧落盘。

### 5.5 通用收尾、token 落盘矩阵、双向验证、取消、错误码与互配收敛

**token 落盘矩阵（两种模式相同）**：

| 凭据 | 含义 | 谁生成明文 | 谁保存哈希（入站校验用） | 谁保存 0600 明文文件（出站调用用） |
| --- | --- | --- | --- | --- |
| `token_a_calls_b` | A 调 B 时带 | **B**（finish 时生成） | **B**：写入 **A** 那行的 `inbound_token_hash` | **A**：`tokens/<B 的 peer_id>.token`（从 `enc_token_b` 解出） |
| `token_b_calls_a` | B 调 A 时带 | **A**（finish 前生成） | **A**：写入 **B** 那行的 `inbound_token_hash` | **B**：`tokens/<A 的 peer_id>.token`（从 `enc_token_a` 解出） |

- 双方写 `peers` 行时同时写入对方 `name`、完整 `identity_pubkey`、`tls_fp`、`base_url`（对方自报并签名的 `public_base`）与初始 `addrs`（至少含 `base_url` 的 `host:port` 和握手 TCP 来源 IP 配对方 `public_base` 端口，去回环）。
- 配对完成后双方销毁内存 `pair_id` 会话（PIN、临时私钥、`K`/`K_enc` 立即 `zeroize`），重放 finish 一律 `410`。
- **配对后双向实测验证（替代旧的只测单向）**：落盘后双方各自后台对对方 `base_url` 用钉 `tls_fp` 的 HTTPS client（禁重定向）带自己的出站 token 请求 `GET /agents`（10 秒超时）：返回 200 则该地址记入已验证可用并更新 `last_seen_at` 与 `addrs` 首位；连接失败则尝试 `addrs` 其它候选地址并后台退避重试；返回 401 在界面标「凭据不匹配，需重新配对」供人点击重配（不自动用 open 覆盖）。
- **重配幂等**：同一 `identity_pubkey` 再次配对成功视为凭据轮换，按 `peer_id` 覆盖旧 `peers` 行与旧 token 文件，不产生重复设备，旧 token 立即失效。
- **双向取消路由 `POST /pair/cancel`**：A 调本机 `/api/peers/pair/{pair_id}/cancel` 时，A 本地作废会话的同时后台向目标发一次 `POST /pair/cancel`（最多等 3 秒，失败也只保留本地取消）；B 收到后删掉会话与 PIN、关 B 弹窗并返回 `{"ok":true}`（`pair_id` 不存在同样返回 `{"ok":true}`）。B 主动取消同理清本地并发 best-effort 通知 A。

**配对路由统一错误响应表**（body 为 JSON `{"error": code, "attempts_remaining"?: int}`；这些非 2xx 是普通 REST 响应，不带 JSON-RPC 包装）：

| HTTP 状态 | `error` 值 | 触发条件 |
| --- | --- | --- |
| 400 | `invalid_request` | JSON 解析失败、含未知字段、base64/hex 长度或字符非法、`public_base` 不是合法纯 https origin、`pin` 不是恰好 6 位 ASCII 数字 |
| 400 | `pin_mismatch_or_bad_sig` | PIN `confirm_a` 不符或 `sig_a` 验签失败且还有剩余次数（带 `attempts_remaining`） |
| 400 | `handshake_verification_failed` | open finish 验签/解密失败 |
| 403 | `open_pairing_disabled` | open finish 时 B 的免密开关已被关为 false |
| 409 | `attempt_conflict` | `attempt` 跳号、同序号不同 `spake2_a` 负载重发、或在非预期状态下提交 pake1/finish |
| 410 | `pair_expired_or_unknown` / `attempts_exhausted` | `pair_id` 从未存在、120 秒总 TTL 过期、已取消/完成/烧毁（统一用前者防探测），或尝试次数用尽 |
| 429 | `rate_limited` | 命中来源 IP 频率限制或全局并发会话上限（带 `Retry-After` 秒数响应头） |

- **通用限速**：会话总 TTL **120 秒**；同来源 IP 每分钟最多 **10 次** `/pair/start`、最多 **30 次**其他 `/pair/*` 请求；全机未完结配对会话上限 **32** 个（满员对新 start 返回 429）。日志只记 `pair_id` 前 8 位与错误码，不记 PIN、签名、token、共享密钥。
- **并发双向互配收敛**：A 连 B 与 B 连 A 同时发生时，各按 `pair_id` 独立完成，后完成者覆盖本端相应 token/哈希使两端收敛到最后一次握手的凭据对；若一方在轮换窗口内用旧 token 收到 401，自动重读当前 0600 token 文件**重试一次**（仍 401 则停止并报错）。

## 6. 配对后调用、主体与 ACL 契约

1. **鉴权顺序**（对端监听器受保护路由的中间件）：
   - 若本机 `peer.enabled=false`，对端监听器根本不绑定（外部连接失败，不存在返回 401 的监听器）。监听器开启时：校验 `Authorization: Bearer <token>`，对所有有效 peer 的 `inbound_token_hash` 做常量时间比较（先对候选 token 算 SHA-256，再与存储哈希比较）；未命中、对应 peer 已被删除/解绑一律返回 `401` + `WWW-Authenticate: Bearer`。
   - 验证通过后，中间件解析出 `peer_id` 并查该 peer 的最新 ACL 快照（`allowed_cards`、`tool_policy`、`allow_delegate`、`allow_peer_relay`、`sandbox` 与每 peer 并发上限 `max_running_tasks`），构造 infer `Principal("peer:<peer_id>")` 与 `GateDecision` 交给门控路由。
2. **卡片 ACL**：对端请求卡 `<id>` 时必须同时满足：卡片存在、`InferAgent.shared == true`、该 peer 的 `allowed_cards` 含 `"*"` 或含 `<id>`。任一不满足返回 **404**。`GET /agents`、根卡片、`agent-card.json` 与 `dispatch` 用同一过滤规则。
3. **主体注入**：交给 infer 的请求使用扩展中的 `peer:<peer_id>`（由 `dispatch` 剥掉外部 `x-iris-principal` 后写内部头）。会话键为 `<peer:<peer_id>>!<card_id>!<contextId>`；跨主体 `GetTask`/`CancelTask`/`SubscribeToTask` 一律 `TASK_NOT_FOUND`（数值错误码 `-32001`，reason `TASK_NOT_FOUND`）。
4. **metadata 清洗、contextId 预生成与 MCP 注入（只由门控一处最终改写，杜绝内层把外层注入的值又删掉）**：
   - 宿主对端中间件只负责验证 token、生成 `GateDecision`（其中包含 `mcp_injection = ReplaceWith(服务端可信 Vec<McpConfig>)`、`allow_parent_task_id=false`、`scope_allow_delegate = peer.allow_delegate`），**不直接改请求体里的 `iris.mcp`**。
   - 唯一改写动作由 `infer` 的 `gated_agents_router` 在分发前执行：
     1. 若是 `SendMessage`/`SendStreamingMessage`（或 REST `message:send`/`message:stream`）且 `message.contextId` 为空：门控先生成一个新的 32 位随机小写 hex `contextId` 写进 `message.contextId` 标准字段（这样首条请求就有确定的 contextId，响应也会带回同一个值）。
     2. 从请求级 metadata（JSON-RPC `params.metadata` / `SendMessageRequest.metadata`）和消息级 metadata（`params.message.metadata` 及 REST 对应字段）中**一律删除**保留键：`iris.mcp`、`iris.parent_task_id`、`iris.usage`，以及所有 `khala.` 前缀的键；非保留的普通业务 metadata 保留；`iris.trace_id` 只在格式合法（1–64 位 ASCII 字母数字或 `-`）时保留，否则替换为新随机 32 位 hex。
     3. 当 `mcp_injection == ReplaceWith(list)` 时把 `list` 写入请求级 `params.metadata["iris.mcp"]`（即 `core` 客户端 `SendMessageRequest.metadata` 透传到 `ExecutorContext.metadata` 的同一位置）；`Deny` 则不写；只有本机可信入口才用 `AllowClient`。
     4. 把 `allow_parent_task_id` 与 `scope_allow_delegate` 写入请求扩展（由 `dispatch` 像 `Principal` 一样剥外部同名头后写入内部头给 executor 读取）。
   - 宿主作用域 MCP 地址固定为 `http://127.0.0.1:<本地回环端口>/api/mcp`，作用域凭据放 `McpConfig.authorization = "Bearer <scope_token>"`（**严禁把 scope_token 放进 URL path 或 query**，防止 `McpConfig` Debug/URL 日志泄露）。
5. **会话作用域与缓存键**：对端会话的宿主 MCP 作用域缓存键固定为 `(peer_id, contextId)`，同一 `(peer_id, contextId)` 复用同一 `scope_token`，因此跨轮 `session_allowed` 能延续；不同 `contextId` 不共享。作用域过期清理（如无活动超过 24 小时）或任务终结清理时同时丢弃其 `session_allowed`。
6. **并发准入（下沉到执行器，防本地子代理绕过）**：每个 peer 的 `max_running_tasks` 默认 **8**（属入口/主体准入，不是推理预算）。
   - infer 执行器在 `run_task` 算出最终归属主体 `owner`（含从 UDS 继承来的子任务）之后、开始推理之前，按 `owner` 在共享 `Shared` 计数器上做原子准入：若该 `owner` 配置了上限且当前运行数已达上限则拒绝执行，并在守卫结束时释放计数。这样远端任务通过本地 `delegate` 派生出的 UDS 子任务也计入同一个 `peer:<peer_id>` 配额，绕不过去。
   - 外层 HTTP 请求超限：网关/入口返回标准 **HTTP 429** + `Retry-After: 1` 头 + body `{"error":"rate_limited","retry_after":1}`（官方 `a2a-client-lf` 对非 2xx 直接报传输错误，不会误当 200 任务结果）。执行器内子任务超限：返回上游 `A2AError` 数值错误 `INVALID_REQUEST`（`-32600`），message 以 `"rate_limited: "` 开头，经 `core::a2a` 归一成父模型可见的工具错误。
7. **解绑与权限修改**（都在本机回环 `/api/peers/{peer_id}`）：
   - `PUT`：修改 `allowed_cards`、`tool_policy`、`allow_delegate`、`allow_peer_relay`、`sandbox`（校验合法且不为 `"default"`）或备注名。
     - **放宽权限**（只增卡、把 off 改 allow/ask 等）：立即对新请求和新工具连接生效，不取消已在跑任务。
     - **收紧权限**（减少 `allowed_cards`、某工具改成更严/off、`allow_delegate` 改 false、换 `sandbox`）：立即让该 peer 所有现有会话作用域的缓存 `session_allowed` 与新工具列表失效（旧 scope token 失效或下轮强制重算），并调用 infer `cancel_principal("peer:<peer_id>")` **取消该 peer 当前全部在跑任务**（防止持旧权限的任务无期限继续跑）。判定收紧/放宽不确定时一律按收紧处理（取消在跑任务）。
   - `DELETE`：删除 `peers.db` 行与 0600 token 文件、清缓存，后续请求立即 401，并 `cancel_principal` 取消该主体全部在跑任务、关闭活动流。
   - 本机身份密钥默认不因解绑单个对端而重置；「重置本机身份」需二次确认并使全部配对失效。

## 7. 对端引荐列表、一键导入与批量组网契约

### 7.1 概念区分（产品与安全语义必须分开）

1. **拉取引荐（对端列表发现）**：A 向**已与 A 配对**的设备 B 请求它认识的设备列表，拿到 C、D、E 等设备的身份信息与可达地址提示。因为 A 与 B 之间走已认证的 HTTPS（证书固定 + Bearer），这份列表来自可信的 B；但仍需本地重算校验 `peer_id`。
2. **一键导入**：把引荐条目批量写入 A 的**候选发现列表**（`candidates`），界面立即多出这些「待连接设备」。**导入不等于配对**，导入后不自动允许对方调本机，也不代表对方已信任本机。
3. **一键连接 / 批量配对**：对候选列表里勾选的一组或全部目标批量发起配对，每台目标按它自己当时的 `peer.open_pairing` 开关决定要不要 PIN：开免密的自动直连完成；没开免密的进入本批次「待输 PIN」队列，用户在批量面板里为它们逐个填 PIN。任何情况下**都不能**用 B 的引荐绕过 C 自己的 PIN 要求。

### 7.2 对端引荐接口（在 B 的对端 HTTPS 监听器上）

- **`GET /peers/referrals`**：必须带 `Authorization: Bearer <token_a_calls_b>`（即 A 作为已配对对端调 B 的 token），失败 `401`。
- 响应 JSON：
  ```json
  {
    "v": 1,
    "peers": [
      {
        "peer_id": "32位hex",
        "name": "C的设备名",
        "identity_pubkey": "base64...",
        "tls_fp": "64位hex证书指纹",
        "base_url": "https://c-host:47620",
        "addrs": ["192.168.1.23:47620", "c-host.local:47620"],
        "last_seen_at": 1700000000
      }
    ]
  }
  ```
- 只列 B 自己 `peers` 表里的已配对设备（不含 B 自己的 `peer_id`、不含未配对候选），按 `last_seen_at` 降序，单次最多 **256** 条。
- 每条记录显式**不含**：任何 token 明文或哈希、token 文件路径、`allowed_cards`/`tool_policy`/`sandbox` 等 ACL、共享卡片内容。C 共享哪些卡由 A 与 C 配对成功后自己去调 C 的 `GET /agents` 得知。
- **A 侧本地校验**：对每条引荐计算 `hex(SHA-256(identity_pubkey 解码字节)[..16])` 必须等于 `peer_id`；`base_url`（若带）必须是合法纯 https origin；不相等或格式非法的条目丢弃并记诊断。`base_url` 与 `addrs` 合并进候选地址（`base_url` 优先），同 `peer_id` 来自多个来源时合并 `addrs`（去重、上限 8），`identity_pubkey` 必须一致（不一致则该 `peer_id` 标为冲突，不参与自动一键配对）。
- 不在后台无限多跳自动洪泛；界面可手动点「同步所有已配对设备的引荐」对本机**一跳内所有已配对设备**各拉一次并合并去重（五六人小团队一两次即可收敛出全网名单）。

### 7.3 本地回环 API（宿主 `/api/peers...`）

| 方法 | 路径 | 请求与行为 |
| --- | --- | --- |
| PUT | `/api/peers/open-pairing` | body `{"enabled": bool}`：写 `config.json` 的 `peer.open_pairing` 并立即更新运行时开关；返回 `{"open_pairing": bool}` |
| GET | `/api/peers/{peer_id}/referrals` | 宿主作为客户端用 `token_a_calls_b` 向该已配对对端拉 `GET /peers/referrals`（钉证书 + 超时如 5 秒）；返回给前端的同时自动合并进本地候选发现缓存 |
| POST | `/api/peers/import` | body 二选一：`{"from_peer_ids":["..."], "all_paired":false}` 或 `{"all_paired":true}`：从一个或多个已配对设备拉引荐并写入候选列表（导入不配对）；返回 `{imported: n, skipped_already_paired: n, conflicts: [...]}` |
| POST | `/api/peers/batch-pair` | body `{"targets":[{"peer_id?":"...","addrs":["..."],"identity_pubkey":"...","tls_fp":"..."}]}`（已在界面做一次批量确认后调用）：按最多 **4** 路并发对目标发起配对；返回每个目标的处理状态（见 7.4），不阻塞等 PIN |
| GET | `/api/peers/candidates` | 当前候选发现列表（合并 mDNS、手动地址、引荐导入的来源与地址） |

- 候选条目若对应的 `peer_id` 已在 `peers` 表中且本地已有有效 token，导入时计入 `skipped_already_paired`（不重复配对、不轮换旧 token）；用户显式点「重新配对/修复连接」才走重配轮换。

### 7.4 批量配对执行状态机（一键连接）

对 `batch-pair` 中每个目标独立跑以下状态机（单目标状态与错误通过 `/api/peers/events` SSE 实时推给前端）：

1. **选地址与预检**：按 `addrs` 顺序（优先最近成功地址）尝试连接目标对端 HTTPS；若目标条目带 `identity_pubkey`（来自引荐或已缓存），先拉公开 `/.well-known/iris-peer`（或在 `/pair/start` 响应里）核对 `identity_pubkey` 与 `peer_id` 一致，不符换下一个候选地址或标失败（防止同一 IP:端口 换了另一台机器）。
2. **发 `/pair/start`**：拿到响应里的权威 `mode`（不相信之前的 `open_pair=1` 提示）：
   - **`mode="open"`**：目标开了免密开关，直接按 5.4 完成 X25519 + 签名 + token 交换并落盘（不再弹 PIN 框，也不再逐台问确认，因为用户在批量按钮已确认整批），结果标记 `paired`。
   - **`mode="pin"`**：目标关了免密开关，目标的屏幕此时已经弹出它自己的 6 位 PIN；本机该目标状态改为 **`awaiting_local_pin`**（带 `pair_id`、目标名称、`expires_in_secs`），等待用户在批量配对面板输入 PIN。批量接口在全部 `open` 目标完成、所有 `pin` 目标都进入 `awaiting_local_pin`（或失败）后立即返回汇总 `{results:[...]}`，不挂起 120 秒等输入。
3. **批量面板输 PIN**：界面列出所有处于 `awaiting_local_pin` 的目标（每台显示目标名称与独立 6 位输入框），用户逐台输入提交到已有的 `POST /api/peers/pair/{pair_id}/pin`（同 PIN 协议无新规则）；超时、取消、失败在列表中逐条标红可单独重试。
4. **典型五六人全网状互连流程（验收场景）**：五六人都在各自设备弹窗打开免配对开关 → 其中任意两人先配对（或直接局域网 mDNS 互见一键配对）→ 每人点「一键导入（全部已配对来源）」拿到其余所有人的设备地址与公钥 → 点「一键连接全部未配对」→ 几秒内全员两两互配成完整网状图 → 各自关掉免配对开关（已配对关系保留）。

## 8. 统一智能体空间中的位置（跨文档一致性）

- 对端一张共享卡在本地目录中的规范引用为 `peer:<peer_id>/<card_id>`，本机卡为 `local:<card_id>`（定义见 `components.md`）。
- `peer:<peer_id>/<card_id>` 在**本机**表示「去那台已配对设备调用它的 `<card_id>`」；对端那台机器收到调用后，卡 id 是它本地的 `<card_id>`，它的主体是发起方的 `peer_id`。不同机器上的 `local:foo` 是不同的卡，文档与提示词都必须强调 `local:` 相对于执行该调用的 infer 实例。
- 本地用户直接在聊天窗口与远端卡对话时，宿主是 A2A **客户端**：直连对端 HTTPS A2A 端点（钉证书 + `token_a_calls_b`），**不经本地 infer 中转**，也不发送本机 `iris.mcp`。模型上下文存在**远端机器的 infer**（`infer.db`），本地只保存界面消息快照与对端返回的 `contextId`/`taskId`。
- 本地 infer 的 `delegate` 调远端卡时，使用同一套「钉证书 + 出站 token」配置与官方 `A2AClient`；目标权限同时受卡片自身 `allow_delegate`、当前主体对 `target` 的可见性以及远端对端对本机的 ACL 约束。

## 9. 复用评估与依赖边界（不造轮子核对）

| 能力 | 复用方案 | 为什么不自研 |
| --- | --- | --- |
| A2A 卡片、JSON-RPC/REST、流式、取消 | `a2a-lf`、`a2a-server-lf`、`a2a-client-lf`、`core::a2a` | 上游已有完整实现；自定义客户端仅通过给 `A2AClientFactory` 传自定义 `reqwest::Client`（复用 `client_from_card_over_socket` 已示范的工厂注入方式）接入证书固定与官方 `AuthInterceptor::bearer` |
| HTTPS 服务端 | `a2a_server::tls`（`axum-server` + `rustls`） | 上游模块直接导出匹配版本；只需补证书生成（评估 `rcgen`）与固定叶子证书校验（rustls 自定义 verifier 或按指纹配置单根信任） |
| PIN 认证密钥交换与加密 | 评估 `spake2` crate（SPAKE2）；AEAD **固定 `chacha20poly1305` crate（ChaCha20-Poly1305）**；HKDF/HMAC 用 RustCrypto `hkdf`/`hmac` | 6 位 PIN 熵低，只有 PAKE 能防被动抓包离线穷举；线格式算法不保留多选一，避免两端解不开 |
| 免 PIN 直接配对的临时密钥与身份签名 | `x25519-dalek`（临时 ECDH + `was_contributory` 校验）、`ed25519-dalek`（Ed25519 `verify_strict` 验签）+ HKDF/AEAD | 不手写 ECDH/签名数学；只负责组合与序列化绑定 |
| 局域网发现 | 评估 `mdns-sd` crate | mDNS/DNS-SD 是标准协议，覆盖缓存、重名、组播收发；不自写 UDP 广播帧 |
| 设备密钥 | `ed25519-dalek` + `getrandom`（已在依赖）+ `sha2`（已在依赖） | 复用成熟签名与随机数库 |

## 10. 当前实现基线与验收

**当前实现基线（写 PRD 时核实）**：
- 桌面宿主只监听 `127.0.0.1:0`（`IRIS_APP__LISTEN` 无回环强制）；`/api/*` 无鉴权；无对端端口、无 TLS、无 mDNS、无配对、无设备存储、无免密开关、无引荐列表、无卡片共享字段与 ACL。
- `infer` 只有单 Bearer token 对外入口，`Principal` 私有且固定为 token 摘要；`agents_router` 无卡片 ACL；卡片 `security_schemes` 为空。

**验收标准**：
1. 端口隔离：尝试以 `0.0.0.0` 启动本地 UI 监听被拒绝；对端 HTTPS 端口访问 `/cards`、`/provider`、`/api/state`、`/api/mcp`、`/khala/mcp` 全部 404。
2. **PIN 模式方向、状态机与重试（开关关闭）**：
   - A 发起后 PIN 只出现在 B 的界面；A 回环提交 PIN 才发 pake1，B 不输入数字。
   - 用真实 `spake2` 实例测试：第 1 次输错 PIN 后 A 本地验 `confirm_b` 失败不发 finish，A 直接改输正确 PIN 发 `attempt=2` 的 pake1 能成功，且 B 的 `used_attempts` 正确计为 2、剩余 3 次；同 `attempt` 同 `M` 重发返回完全相同的 `N`/`confirm_b` 不增加计数；同 `attempt` 不同 `M` 返回 409。
   - A 在第 3 次输错后永远不发 finish：B 在 `AwaitingConfirm` 30 秒超时（测试可注入时钟/缩短 deadline 常量）后自动退回 `AwaitingPin`；累计 5 次尝试未成功（或第 5 次错后触发 cancel/超时）会话变 Burned，后续请求一律 410。
   - 抓包验收分两层：**网络 pcap** 全程（含 TLS 之后的测试请求）不出现 PIN 或 token 明文字节；**应用层请求体**仅检查 `/pair/start`、`/pair/pake1`、`/pair/finish` 三个 JSON body 不含 PIN/token 明文（`enc_token_*` 为 ChaCha20-Poly1305 密文 base64），后续 `/agents` 请求单独验证只带预期 Bearer token 且走 HTTPS。
3. **身份冒用与密码学负例**：攻击者拿真 A 的公开 `identity_pubkey` 配攻击者自己的 `tls_fp` 发起 PIN 配对：由于伪造不出真 A 的 `sig_a`，`finish` 必被拒，B 的 `peers.db` 不会写入假记录；伪造 `sig_b`、错 `confirm_b`、篡改 transcript 任一字段（含 `public_base_a/b`）、`pair_id` 重放、非 contributory ECDH（open）均失败。
4. **免密开关切换**：默认 `open_pairing=false`；打开后无需 PIN 直连成功；open 会话 `start` 后、`finish` 前关掉开关，finish 返回 403 且会话作废，已配对旧设备仍可正常调用；模型可用工具与 `settings_set` 参数中没有打开免密开关的能力。
5. **open 握手安全**：无期望公钥的 open 配对载荷中也看不到 token 明文（只有 AEAD 密文）；伪造 `sig_a`/`sig_b`、改 `ephem_pub` 导致低阶点（非 contributory ECDH）或非 64 字节签名均失败。来自引荐的 open 配对若目标实际 `identity_pubkey` 与引荐不符，在发 `finish` 前就中止。
6. **证书固定、URL 固定与主体**：正确证书 + 正确 token 200；不同指纹证书被拒；TLS 握手签名验证必须真实（伪造 CertificateVerify 签名被拒）；卡片 `supportedInterfaces` 若被恶意改成第三方 `https://evil.example` 或被改成 `http://`，客户端连接仍只打已验证的 `base_url` origin 且不向第三方泄露 token；返回 302 到外部地址时不跟随（`redirect::Policy::none()`）；伪造 `x-iris-principal` 无效。
7. 隔离、ACL、并发与权限收紧：两个 peer 相同 `contextId` 互不串上下文；隐藏卡对所有接口一致 404；解绑后旧 token 立即 401 且在跑任务被取消；某 peer 已达并发上限时，它经本地 `delegate` 派生的 UDS 子任务同样被计入配额拒绝超额；收紧 `allowed_cards`/`tool_policy` 会取消该 peer 在跑任务。
8. 发现兜底：mDNS 可发现真实端口与 `open_pair` TXT；禁 mDNS 时手动 `IP:端口` 可完成配对。
9. **引荐与一键导入**：
   - 未带已配对 Bearer 调 B 的 `/peers/referrals` 返回 401；响应里不含任何 token 字段、ACL 字段。
   - A 从 B 一键导入后，候选列表出现 C 的地址和公钥，但 A 的 `peers` 表在配对完成前不含 C，C 调 A 仍 401。
   - C 开免密时，`batch-pair` 一键把 C 自动配对成功；D 关免密时，`batch-pair` 不绕过 PIN，而是把 D 标为 `awaiting_local_pin` 且 D 屏幕弹出 PIN，直到 A 输入 D 屏幕上的正确 PIN 才配对成功。
   - 并发双向互配（两台同时向对方 `batch-pair`）最终双方 token 一致可用；5 台模拟节点按 7.4 流程全部开免密→一键导入→一键连接→全互配成功（任意两台互调 200），关开关后连接保持。
10. **回环 API CSRF 防护**：对 `/api/approval/{id}` 或 `/api/peers/open-pairing` 发 `text/plain` 或缺失 `Content-Type` 的非 GET 请求返回 415；带 `Origin: http://evil.example` 或 `Sec-Fetch-Site: cross-site` 返回 403。
