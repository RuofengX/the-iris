# 主机原生浏览器与 CDP MCP 契约参考（browser）

> 性质：技术与接口契约参考（非 PRD）。产品需求、行为规则与验收标准以 `docs/prd/browser.md` 为准；本文件承接原 PRD 中的接口、配置、协议与实现约束细节，供设计与实现参考。与代码现状冲突处以代码及最新审计为准。
>
> **工具数量基线说明**：本文件下文的工具清单与计数沿用原 PRD 口径（17 个 `browser_*` 工具）；代码现状已经包含第 18 个工具 `browser_save`（见第 5 节工具表对应行）。实施与验收以统一后的完整 18 工具清单为准；文中「恰好 17 个」「恰好暴露 17 个」等措辞仅作原始基线记录。
>
> 适用范围：`crates/desktop` 内的宿主浏览器管理模块（`browser` 模块）、浏览器 MCP 服务 `/api/browser/mcp`、内嵌实时面板与原生 Chrome 窗口协同，以及 Chrome/Chromium 主机原生证书/摄像头能力。
> 本文件描述**目标终态契约**（未实现部分不冒充已完成）。浏览器与 USB 设备**均在主机操作系统层面运行**，不进 `boxes` 沙箱容器；旧方案中「容器内 Xvfb + noVNC + USB 透传」的设想**作废，不进入本契约**。
> 相关契约：`docs/prd/components.md`、`docs/prd/iris-app.md`（会话作用域 `ScopeRegistry`、策略、多会话）、`docs/prd/infer.md`（`iris.mcp` 合并规则）。

## 1. 定位与硬边界

1. **浏览器跑在主机 OS，不进沙箱**：每个浏览器实例由宿主 App 在主机上直接拉起一个原生 Chromium/Chrome 进程。因此：
   - 主机上的 USB 证书设备（U盾/智能卡，宿主 `pcscd` + PKCS#11 驱动）**直接被 Chrome 原生读取**，不需要 USB 透传、USB/IP 或 PC/SC 容器转发；
   - 主机摄像头、麦克风可直接供 `getUserMedia` 人脸核验使用（按 Chrome 权限策略白名单授权）；
   - 浏览器扩展、厂商本地 Native Messaging 控件、本地 `127.0.0.1` 安全控件都在主机原生环境运行（Windows 主机上可直接用 Windows 控件；Linux 主机上用 Linux 驱动/控件；若厂商只提供 Windows 控件而当前主机是 Linux，浏览器同样跑不了该控件，必须明确提示，不假装兼容）。
   - **保留 Chromium 自身沙箱**：主机 Chrome 不因为容器限制而被迫加 `--no-sandbox`（默认不加）。
2. **统一用 Chromium 系 CDP，不用 Tauri 默认 WebView 替代**：
   - 事实依据：Tauri 2.13 / `wry 0.58.2` 在 Linux 的后端是 WebKitGTK（`webkit2gtk 3.1.0`），`wry` 源码中没有 CDP 接口（只提供 `evaluate_script` 与打开 inspector 窗口）；WebKitGTK 客户端证书走 GnuTLS `GTlsCertificate` 回调，与 Chrome 的 NSS PKCS#11 / U盾扩展生态不同，政务/银行证书登录控件通常也不支持 WebKitGTK。
   - Windows 上 `wry` 虽是 WebView2（能走部分 WebView2 DevTools 方法），但为跨平台一致与完整 Chrome 扩展/控件能力，本契约统一使用**主机原生 Chromium/Chrome + CDP**（Linux 实测本机已有 Chromium 159；启动解析顺序见第 3 节）。
   - 不引入重型 CEF 二进制打包，也不用 GTK/X11 窗口硬重父（reparent）外部 Chrome 窗口（Wayland/XWayland 下不稳定）。
3. **App 包装 CDP 启动与连接，模型只调 MCP**：浏览器进程与 `--remote-debugging-*` 启动参数由宿主 App 生成和管理；宿主用 `chromiumoxide`（只作 CDP 客户端）连接本机 CDP。对 infer 暴露能力的方式是**一个独立的浏览器 MCP 服务 `/api/browser/mcp`**（`rmcp` Streamable HTTP），宿主通过 A2A 标准请求 metadata **`iris.mcp` 里的 `McpConfig` 数组**把它下发给 infer，由 infer 当普通 MCP 工具合并进模型工具集。模型拿到的只是 `browser_*` 工具，**从不直接拿 CDP WebSocket 地址去连**。
4. **多开与标签隔离**：
   - **实例（Browser Instance）= 一个独立 Chrome 进程 + 独立非默认 `--user-data-dir`**：Cookie、登录态、缓存、证书选择记录、下载目录互相隔离。实例 ID 格式 `bi_<16位小写hex>`（8 字节随机）。
   - **标签页（Tab）= 实例内的 CDP Target**：`tab_id` **直接使用上游 CDP `targetId` 字符串**（不自造映射表）；返回里附给人看的序号 `index`（1、2、3…）。同一实例内的 Tab 1、2、3 共享该实例的 Cookie（等同普通 Chrome 的一个窗口开三个标签）。
   - 每个本地会话默认拥有自己新建的实例；跨会话复用实例必须显式授权（见第 4 节）。
5. **默认直接渲染在 Iris 同一个窗口里，原生弹窗交给浮出的真 Chrome 窗口**：
   - **`embedded`（同一窗口内嵌渲染，默认）**：用户看到的浏览器标签栏（Tab 1、2、3）、地址/导航栏和网页画面都直接画在 **Iris 主窗口内**（前端组件 + 实时画面流），浏览器网页界面就在同一个窗口里。底层网页引擎是主机原生 Chrome（保证 CDP、U盾、摄像头、扩展能力）；原生 Chrome 窗口本体隐藏在 Iris 后面保持运行并持续出画面。
   - **`attached`（可切换的独立原生窗口模式）**：用户也可以随时点「弹出为独立窗口」把该实例的原生 Chrome 窗口摆到 Iris 旁边并排看（适合多屏或对照操作）。
   - **原生弹窗铁律**：CDP 截图 / `Page.startScreencast` **只能渲染网页内容区**，看不到也点不到 Chrome 原生证书选择框、PKCS#11 PIN 弹窗、文件选择框、下载确认、权限气泡和 JS alert。这些环节让原生弹窗/原生 Chrome 窗口以弹出形式浮到 Iris 上方让用户操作（例如点一下弹出在屏幕中央或 Iris 上方的原生弹窗），操作完回到同一个 Iris 窗口继续看网页；绝不用内嵌画布假装显示了原生弹窗。

## 2. 架构分层与复用

| 层 | 归属 | 职责 |
| --- | --- | --- |
| 宿主 `browser` 管理模块 | `crates/desktop/src/browser.rs`（新模块，宿主内部） | 拉起/关闭主机 Chrome 子进程；读 `DevToolsActivePort` 拿回环 CDP 端口；维护实例表与标签表；持有 `chromiumoxide` 连接；管人机接管状态机与输入互斥锁；管密码保险柜（0600 文件） |
| 浏览器 MCP 服务 | 挂在本地回环监听器的 `/api/browser/mcp` | 用 `rmcp` 提供恰好 **17 个** `browser_*` 工具；校验会话 `scope_token`；按作用域校验实例访问权 |
| 模型工具下发 | 宿主 `turn.rs` 组 `iris.mcp` 时追加一个 `McpConfig` | 与主作用域 `/api/mcp` 并列放进 `iris.mcp` 数组（`infer` 的 `effective_tools` 已支持多 MCP 数组合并，重名按 `DuplicateTool` 拒绝） |
| 前端与窗口 | React 内嵌面板组件（画在 `main` 同一窗口内，默认） + 可切换的宿主原生 Chrome 窗口 | 内嵌面板直接渲染标签栏、地址导航栏、实时网页画面与接管状态；原生 Chrome 窗口作为隐藏后备渲染器，并在证书/PIN 等原生弹窗环节临时浮出 |

**不造轮子核对**：CDP 客户端用 `chromiumoxide = "0.9"`（不开 `fetcher` 下载特性，不自己写 CDP WebSocket 协议）；MCP 服务用已有 `rmcp`；Tauri 窗口用稳定 `tauri::WebviewWindow`（内嵌面板直接画在 `main` 窗口的 React 页面里，不需要额外 WebView，也不开 unstable 子 webview 特性）；窗口摆位/置顶用 Chrome 官方 CDP `Browser.getWindowForTarget` 与 `Browser.setWindowBounds`（不依赖 `wmctrl` 等外部窗口命令）。自研仅限宿主会话/实例编排、作用域权限与 MCP 工具参数到 CDP 的映射胶水。

## 3. Chrome 实例启动与运行契约

### 3.1 可执行文件解析与启动参数（模型不可改启动 flags）

- 可执行文件解析顺序：`config.json` 的 `browser.executable`（非空时必须是存在的可执行文件绝对路径）→ 环境变量 `IRIS_APP__BROWSER_BIN` → `PATH` 中的 `chromium`、`chromium-browser`、`google-chrome` → 平台常见绝对路径。找不到时 `browser_open` 返回明确错误提示用户安装 Chromium 或在设置里指定路径。
- 每次新建实例由宿主生成独立目录：`<数据目录>/browser-profiles/<instance_id>/`（目录权限 `0700`，放用户数据如 profile；它是**非 Chrome 默认目录**——Chrome 136+ 安全策略会忽略默认 user-data-dir 上的 `--remote-debugging-port`，独立目录正好规避并隔离 Cookie）。
- 宿主固定拼接的启动参数：
  - `--remote-debugging-port=0`（让 Chrome 自选空闲回环端口并写入 `DevToolsActivePort`，消除先探测端口再释放的竞态）
  - `--remote-debugging-address=127.0.0.1`
  - `--user-data-dir=<上述实例目录>`
  - `--no-first-run`、`--no-default-browser-check`、`--disable-dev-shm-usage`、`--password-store=basic`
  - **防遮挡节流参数**（默认 `embedded` 模式下 Chrome 窗口被 Iris 主窗口挡在后面，必须保证它持续绘制网页画面，不暂停出帧）：`--disable-backgrounding-occluded-windows`、`--disable-renderer-backgrounding`、`--disable-background-timer-throttling`（只影响绘制与定时器节流，不关闭任何安全沙箱）
  - `headless=true` 时加 `--headless=new`（`headless=false` 默认不加）
  - 初始 `url`（只允许 `about:blank` 或 `http://`/`https://`；缺省 `about:blank`）
- **明确不加**的参数（除非主人改配置文件显式开启高级调试项，模型参数里永远没有这些字段）：`--no-sandbox`、`--disable-web-security`、`--use-fake-ui-for-media-stream`、`--allow-file-access-from-files`、远程公网 IP 调试绑定。
- CDP 端点发现：宿主轮询读取 `<user-data-dir>/DevToolsActivePort`（第一行为端口号，最多等 15 秒），再向 `http://127.0.0.1:<port>/json/version` 取 `webSocketDebuggerUrl`，用 `chromiumoxide::Browser::connect` 建立宿主唯一 CDP 主连接。页面 target 通过 `Target.setDiscoverTargets` 与 flat session 附加（`Target.attachToTarget`）管理。
- **CDP 端口安全边界**：CDP WebSocket 协议本身无鉴权，只靠 `127.0.0.1` 回环与随机端口。因此：实例存活期间端口可用，但模型拿不到它；实例关闭（`browser_close`、会话结束按配置回收或宿主退出）时宿主先调 `Browser.close` 优雅关闭，超时后终止子进程并确保不再残留调试端口。后续硬化项（不在本次实现承诺内）：评估 `--remote-debugging-pipe`（fd 3/4，不开 TCP 端口），因 `chromiumoxide` 当前只支持 ws/http，若自研 pipe 传输需单独按「不造轮子」规则论证。
- **NSS / PKCS#11 模块配置（主机层面）**：
  - 若用户配置了 U盾 PKCS#11 模块（如 OpenSC `/usr/lib/x86_64-linux-gnu/opensc-pkcs11.so` 或厂商 `.so`），宿主在启动 Chrome 前用 `modutil`（若系统有 `libnss3-tools`）向该实例 profile 对应的 NSS DB（`sql:<目录>`）注册模块（模块已存在则跳过）；同时探测 `$HOME/.pki/nssdb` 与 `~/.local/share/pki/nssdb` 的新老 NSS 路径兼容。
  - 未配 PKCS#11 或 `modutil` 不存在时不阻塞普通网页浏览；需要证书登录且 Chrome 原生弹不出证书框时，界面明确提示配置 `browser.pkcs11_modules`。
  - **不强制要求写 `/etc` 系统企业策略目录**：证书选择默认走 Chrome 原生证书选择弹窗由用户点选（在 `browser_handoff` 中交接）；若管理员自己在系统策略里配了 `AutoSelectCertificateForUrls`，Chrome 原生生效即可。

### 3.2 标签页模型与状态

每个实例在宿主内存保存：

- `instance_id`（`bi_...`）、`profile_dir`、子进程句柄与 CDP 连接句柄、`created_by_scope`（创建它的会话作用域标识）、`allowed_scopes: BTreeSet<String>`（允许访问此实例的会话 scope id 集合）、`headless: bool`、`window_mode: "attached" | "embedded"`。
- `tabs: Vec<TabInfo>`（顺序即标签栏顺序）：`{tab_id: targetId, index: 1..N, title, url, active: bool}`。
- `input_state: "locked" | "unlocked"`（画面输入锁状态，**默认 `"locked"` 锁定**；`locked` 下模型可正常调工具、用户键鼠不转发，`unlocked` 下用户可操作、模型该实例所有工具调用立即报错）。切换只能由用户在界面点击触发（解锁点遮罩、锁定交还点按钮），**没有任何模型工具能改它**。
- 会话作用域对每个实例记住 `last_tab_id`（模型省略 `tab_id` 参数时优先用 `last_tab_id`，若该 tab 已关闭再退回当前 `active` tab；每次工具成功返回里都回显实际使用的 `instance_id` 和 `tab_id`）。

Tab 生命周期规则：
- `browser_open_tab` 用 `Target.createTarget` 开新标签并 `Target.activateTarget`（若 `active=true` 默认 true），更新 `last_tab_id`。
- `browser_switch_tab` 调 `Target.activateTarget` 更新该实例当前 active tab。
- `browser_close_tab` 调 `Target.closeTarget`；若关掉的是该实例最后一个标签页，宿主自动补开一个 `about:blank` 标签，防止窗口直接消失（想彻底关窗用 `browser_close`）。
- 监听 CDP `Target.targetCreated` / `Target.targetDestroyed` / 页面导航事件同步标签标题与 URL，模型和用户手动点 Chrome 原生标签栏时，`browser_tabs` 读到的都是最新真实状态。

## 4. 会话绑定、作用域与权限隔离

1. **MCP 鉴权复用会话 `ScopeRegistry` 的同一个 `scope_token`**：
   - `/api/browser/mcp` 挂在本地回环监听器上（仅回环），校验 `Authorization: Bearer <scope_token>` 或 MCP HTTP 头携带的凭据，在 `ScopeRegistry` 里查该 token。
   - **只有 `kind = LocalConversation(...)` 的本机会话作用域可以调用浏览器 MCP**；查到的是 `PeerSession`（远端对端会话）或无效/已失效 token 一律拒绝（HTTP `401` 或 `403`，对端会话**永不**把 `/api/browser/mcp` 加进它的 `iris.mcp`，即使对端 `tool_policy` 写成 allow 也不给，因为主机浏览器连着主人的 U盾与私人登录态）。
   - 本机会话可访问的实例集合：默认为该会话自己 `browser_open` 创建的实例；另外包括被用户显式共享给该会话的实例（共享操作必须走**本机回环界面 API 确认**，不提供 MCP 工具让模型把别人的浏览器拉进自己会话）。
2. **子代理与 `delegate`**：
   - 本地 `delegate` 子代理按既定规则复用父会话的 MCP 配置（`ScopeRegistry` 里 `inheritable=true` 包括这个 `browser` MCP 条目），因此子代理用**同一个会话 scope token** 访问 `/api/browser/mcp`，自然看到并操作父会话授权的那组实例；若子代理新开实例，`created_by_scope` 记父会话，`allowed_scopes` 含父会话作用域，回到主对话也能接着用。
   - 不同顶级会话之间互相隔离：会话 B 调 `browser_list` 看不到会话 A 的实例；B 即使猜到或从别处看到 A 的 `instance_id` 传给 `browser_goto`，宿主查 `allowed_scopes` 不含 B 立即返回权限错误（403/工具错误），不执行。
3. **`iris.mcp` 下发规则**：
   - 本机会话在组装 A2A 请求的 `iris.mcp` 数组时：主作用域 `/api/mcp` 条目照旧；若当前策略集里**至少有一个 `browser_*` 工具不是 `off`**，则额外追加一项：`McpConfig { name: "browser", url: "http://127.0.0.1:<本地回环端口>/api/browser/mcp", authorization: Some("Bearer <本会话 scope_token>"), ... }`。
   - 会话内所有 `browser_*` 都配成 `off` 时不追加该条目（模型看不到任何浏览器工具）；部分工具为 `off` 时浏览器 MCP 在 `tools/list` 与 `call_tool` 双侧按该会话当前策略过滤（与主聚合 MCP 同一规则）。
   - `iris.mcp` 多个条目合并时 `browser_*` 与其他工具不重名；若用户卡片自带 `mcp` 里手工加了重名 `browser_*` 工具，按 infer 既有 `DuplicateTool` 规则报错，不静默覆盖。

## 5. 浏览器 MCP 工具契约（原文基线：17 个；现状：含 `browser_save` 共 18 个）

所有工具都在 `/api/browser/mcp` 提供，返回 MCP 文本/JSON 内容；除特别标注外参数结构 `#[serde(deny_unknown_fields)]`。所有带 `instance_id` 的工具都先校验它在当前会话作用域可见集合内。

**锁定/解锁总开关（最高优先级，先于策略与其他参数检查之后执行）**：只要当前会话作用域可见的实例中存在任意一个处于 `unlocked`（用户已解锁操作）状态的实例，该会话作用域发起的**全部 18 个 `browser_*` MCP 工具调用一律立即失败返回**（不挂起、不执行任何 CDP 命令，连 `browser_list`、`browser_open` 新建实例也拒绝，避免用户正在输 PIN 时模型弹新窗抢焦点），返回工具错误结果（`is_error: true`），文本固定为 **`目前用户正在操作，请稍等`**。用户点击界面「重新锁定并交还模型」使所有实例回到 `locked` 后，工具立即全部恢复。

| 工具 | 参数（`*` 必填） | 返回与行为契约 |
| --- | --- | --- |
| `browser_open` | `url?`（默认 `about:blank`）、`headless?`（默认 false）、`instance_id?`（传则复用本 scope 已有实例并确保其运行）、`display?`（`embedded` **默认，渲染进 Iris 同一窗口** / `attached` 独立窗口） | 新建或复用实例并返回 `{instance_id, window_mode, headless, tabs:[{tab_id,index,title,url,active}]}`；新实例自动授权给当前会话 |
| `browser_list` | 无 | 返回 `{instances:[{instance_id, window_mode, headless, running, input_state: "locked"\|"unlocked", active_tab_id, tab_count, created_by_this_session: bool}]}`（只列本 scope 可见实例） |
| `browser_close` | `instance_id*` | 关闭该实例 Chrome 进程、释放 CDP 连接、移除 scope 授权；不删 profile 目录（保留 Cookie 供下次复用；物理清理目录由界面显式「清除浏览数据」按钮走回环 API） |
| `browser_focus` | `instance_id*` | 在 `embedded` 模式下把 Iris 内的内嵌浏览器面板展开显示到前台并切到该实例（同时激活对应标签页）；在 `attached` 模式下把独立原生 Chrome 窗口恢复并置前。headless 实例需切有界面模式时按 6.3 处理 |
| `browser_tabs` | `instance_id*` | 返回 `{instance_id, tabs:[{tab_id,index,title,url,active}]}` |
| `browser_open_tab` | `instance_id*`, `url?`（默认 `about:blank`）, `active?`（默认 true） | 新建标签返回 `{tab_id,index,title,url,active}`；`active=true` 时同步切为当前标签 |
| `browser_switch_tab` | `instance_id*`, `tab_id*` | `Target.activateTarget` 切到指定标签并更新 `last_tab_id`，返回该标签摘要 |
| `browser_close_tab` | `instance_id*`, `tab_id*` | 关闭指定标签；最后一个标签关闭后自动补 `about:blank`；返回最新标签列表 |
| `browser_goto` | `instance_id*`, `url*`, `tab_id?` | 校验 URL 为 `http`/`https`/`about:blank` 后导航并等加载事件（默认最多等 30 秒返回当前状态，超时不算进程崩溃），返回 `{tab_id, url, title}` |
| `browser_read` | `instance_id*`, `tab_id?`, `max_chars?`（默认 12000） | 返回 `{url, title, text, elements:[{ref, tag, text, role?, input_type?}]}`；`ref` 为本次读取生成的临时元素句柄编号（形如 `e1`）；**所有 `input_type="password"` 的字段绝不返回 `value`**，普通输入框返回值也截断到 200 字 |
| `browser_click` | `instance_id*`, `ref?`, `x?`, `y?`, `tab_id?` | `ref`（`browser_read` 给出的元素编号，解析到 CSS/节点）与 `(x,y)` 坐标**必须且只能给一种**（两者都缺或都给返回参数错误）；派发 CDP 鼠标点击事件；用户接管时直接报错 |
| `browser_type` | `instance_id*`, `text*`, `tab_id?`, `ref?`, `clear?`（默认 false） | 可选先聚焦 `ref` 元素并按需清空，再用 CDP `Input.insertText` 输入文本（中文直接可用，无需容器装输入法）；目标为 password 字段时返回值只含 `{typed: true}` 不回显原文 |
| `browser_press` | `instance_id*`, `keys*`, `tab_id?` | `keys` 为字符串数组（如 `["ENTER"]`、`["CTRL","A"]` 或单个组合），映射 CDP `Input.dispatchKeyEvent`；Enter 提交等 |
| `browser_screenshot` | `instance_id*`, `tab_id?`, `full_page?`（默认 false）, `save_as?` | 调 CDP `Page.captureScreenshot` 返回图像内容块 + 文本摘要（URL/title）；工具描述与文本里注明「截图只含网页区，原生证书/PIN 弹窗不在图中」；传 `save_as` 时额外写入文件：`local/<路径>` 存本机工作目录，`sandbox/<沙箱名>/<路径>` 存指定沙箱 `/workspace` |
| `browser_save` | `instance_id*`, `selector*`, `save_as*`, `tab_id?` | 按 CSS 选择器定位元素并由宿主保存文件：`<img>` 优先取原图字节（页面内 fetch 失败/跨域无 CORS 时回退元素区域截图 PNG），非图片元素直接回退元素区域截图 PNG；`save_as` 使用统一拉平前缀 `local/<路径>`（本机工作目录根）或 `sandbox/<沙箱名>/<路径>`（指定沙箱的默认工作目录，权限打开时可写宿主或任意沙箱），经 `core::SaveSpace`/`core::save_space::SaveSpace` 寻址规则写入（沙箱部分由 boxes 连接器流式写入目标），返回保存路径与大小；锁定态报 `目前用户正在操作，请稍等` |
| `browser_handoff` | `instance_id*`, `reason*`, `message?` | `reason` 枚举：`pin` / `certificate` / `face` / `password` / `captcha` / `confirm` / `other`。**模型主动请用户帮忙的入口**：若目标实例当前为 `locked`，宿主把它切到 **`unlocked`（解锁态）**，必要时把 Chrome 原生弹窗/原生窗口浮到 Iris 上方（headless 实例按 6.3 先切 headed），并在面板顶部显示请求原因（`message`）与「请完成后点『重新锁定并交还模型』」提示；本工具**立即返回不挂起**：`{"status":"unlocked_for_user","message":"浏览器已解锁交给用户操作。用户锁定交还前，你的浏览器工具调用会返回稍等。请结束本轮浏览器操作并等待用户交还。"}`。若调用时实例已处于 `unlocked`，按 6.4 统一规则立即报错「目前用户正在操作，请稍等」。 |
| `browser_fill_password` | `instance_id*`, `tab_id?`, `ref?`, `origin?`（默认当前 tab origin） | 宿主按当前页面 origin 在密码库精确匹配密码条目（多条匹配弹回环选择框让用户选；origin 不匹配绝不填），由宿主直接经 CDP 注入输入框，**返回与日志绝不包含明文**；策略默认 `ask`（见第 5.1 节说明） |
| `browser_cdp` | `instance_id*`, `method*`, `params?`, `tab_id?` | 受限 CDP 直通（满足高级调试/特殊控件需求）：**默认策略在所有预设中为 `off`**（需用户在工具弹窗手动开启）。即使开启，宿主也维护方法黑名单：`Runtime.evaluate`、`Runtime.callFunctionOn`、`Runtime.getProperties`（防读页面密码框值/执行任意脚本）、`Browser.close`（防绕过关闭语义）默认一律拒绝执行并提示用专门工具；其他 CDP 方法透传给 `chromiumoxide` 底层 `execute` 并回传 JSON 结果 |

### 5.0 统一文件保存目录空间命名法（`local/` 与 `sandbox/`）

宿主与沙箱共用一个拉平的逻辑目录空间，浏览器保存、A2A 产物保存与文件写入工具共用同一套解析规则（`core::save_space`）：

- `local/<相对路径>`：宿主本机工作目录（`workspace_root`，与 `local_fs_*` 同一根）下的 `<相对路径>`。
- `sandbox/<沙箱名>/<相对路径>`：指定名称沙箱容器 `/workspace/<相对路径>`。`<沙箱名>` 即 boxes 租户名（校验规则同 `validate_tenant`），宿主侧对应 `<data_dir>/boxes/workspaces/<沙箱名>/<相对路径>`（bind 挂载，宿主写入容器立即可见，**沙箱断网 `network_mode=none` 也不受影响**）。
- **权限控制**：空间对象带 `allow_local` / `allow_sandbox` 权限开关，权限关闭时对应前缀一律拒绝；权限打开时可同时写入宿主与任意沙箱。各工具仍先过自身策略（`off`/`ask`/`allow`）门控。
- **路径安全**：落盘统一走 `core::dir_ops`（基于 `cap-std` 的跨平台目录能力句柄），拒绝 `..`、绝对路径越界与符号链接逃逸；A2A 产物文件名只取纯文件名部分（剥掉远端给的 `../` 目录段）。
- **覆盖工具**：
  - `browser_save`（`save_as` 必填）与 `browser_screenshot`（`save_as?` 可选）：写 PNG/原图字节。
  - A2A 调用工具（`a2a_*`）与 `delegate`（`save_dir?` 可选）：把返回的文件产物（`Raw` 直接写，`Url` 仅下载 http/https 后写，上限 50MB）保存到 `save_dir` 指定目录，返回 JSON 的 `files[].saved_path` 给出逻辑保存路径；远端对端主体（`peer:`）默认禁止借产物保存写 `local/` 宿主目录。
  - `local_fs_write`：`path` 带 `local/` 或 `sandbox/` 显式前缀时按本命名法写入任意沙箱或宿主（沿用 `local_fs_write` 自身策略门控）；不带前缀保持原有本机相对路径行为。

### 5.1 默认策略值（加入本地 `policy.sets` 与预设）

- 分组名：`"browser"`（在工具目录里大标题「浏览器」）。
- `standard`：`browser_fill_password` 为 **`ask`**，`browser_cdp` 为 **`off`**，其余 16 个 `browser_*` 为 **`allow`**（含 `browser_save`）。
- `strict`：`browser_fill_password` 为 `ask`，`browser_cdp` 为 `off`，`browser_click`/`browser_type`/`browser_press`/`browser_goto` 为 `ask`，其余 `allow`。
- `relaxed`：与 `standard` 相同。
- `open`：`browser_cdp` 仍默认 `off`（防绕过密码读取保护；用户显式改可开），其余 `allow`（含 `browser_fill_password`）。
- `config.json` 版本升级沿用 `upgrade_builtin_entries` 补齐这些新键，不覆盖用户已改的键。
- 以上三态同时作用于 `tools/list` 与直接 `call_tool`（被 `off` 的工具即使被模型构造名字调用也返回「工具已关闭」）。

## 6. 显示形态、多开布局与人机状态机

### 6.1 `embedded`（默认：浏览器界面直接渲染在 Iris 同一个窗口里）

- **画在同一个窗口内**：直接在 Iris 主窗口（`main`）的 React 页面里渲染浏览器视图（作为会话页右侧分栏，或切换顶部「对话 / 浏览器」视图，二者都在同一个 Tauri `main` 窗口内，不另开窗口）。视图组成：
  - **标签栏**：Tab 1、Tab 2、Tab 3…（对应 `browser_tabs` 的 `index` 与 `tab_id`），支持点击切换、点 `+` 新标签、点 `×` 关标签；多开实例时顶部还有实例切换下拉（显示每个实例名与归属会话）。
  - **地址与导航栏**：Iris 自己画的前进、后退、刷新、地址输入框（走 `browser_goto` / CDP 导航），以及「弹出独立窗口」（切 `attached`）、「手动接管/交还」按钮。
  - **网页画面**：宿主对当前实例的活动 Tab 开启 CDP `Page.startScreencast`（JPEG quality 约 70，最大宽 1280），经宿主回环 WebSocket `/api/browser/stream`（带一次性 ticket）推给前端 `<canvas>` 绘制（前端用 `createImageBitmap` 解码减少主线程卡顿，并回 `screencastFrameAck` 防帧积压）。用户在画面上点击、滚轮、敲键由前端发到宿主 `/api/browser/input`，宿主转成 CDP `Input.dispatchMouseEvent` / `Input.dispatchKeyEvent`；中文输入用面板隐藏输入框捕获 IME 合成，合成结束后一次性 `Input.insertText` 提交。
- **底层 Chrome 窗口如何放置（保证有画面又不露第二个窗口）**：
  - 默认 `embedded` 实例仍是有界面的 Chrome（headed，保证证书/PIN/摄像头完整原生支持），它的 Chrome 窗口由宿主用 `Browser.setWindowBounds` 摆到与 Iris 主窗口重合或背后的位置、保持在普通映射（**绝不最小化**），并靠 3.1 的防遮挡节流参数持续渲染画面，用户平时只看到 Iris 这一个窗口。
  - 鼠标键盘焦点：平时焦点留在 Iris 的内嵌画面上，通过 CDP 输入转发给网页；切标签时调 `Target.activateTarget` 激活标签渲染，不强行把 Chrome 窗口抢到最前。
  - 多实例多开：多个实例各自是独立 Chrome 进程（都退在 Iris 后面或错开放在屏幕角落保持非最小化），内嵌面板同一时间聚焦展示其中一个实例，下拉即可切换另一个实例，互不串画面。
- **原生弹窗浮出**：当模型调 `browser_handoff(reason="pin"|"certificate"|...)` 把实例切到 `unlocked`，或用户在解锁态需要处理系统级弹窗时，宿主把该实例的 Chrome 窗口临时提到 Iris 上方（确保原生证书/PIN 弹窗显示在最上层）。Iris 面板顶部始终固定显示「**重新锁定并交还模型**」按钮（原生窗口未完全遮住 Iris 顶部，用户可一键点回；若被遮挡，点击 Iris 任务栏图标唤回 Iris 即可见该按钮）。用户操作完成后点该按钮：实例回到 `locked`、Chrome 窗口本体降回 Iris 下层，模型工具恢复可用。
- 内嵌面板输入默认全部不穿透（见 6.4 锁定/解锁状态机）。

### 6.2 `attached`（可选切换：Iris 旁边的独立原生 Chrome 窗口）

- 用户在内嵌面板点「弹出为独立窗口」（或 `browser_open(display="attached")` / `browser_open` 后调界面切换）时，该实例的 Chrome 窗口移到 Iris 主窗口右侧并用 CDP `Browser.setWindowBounds` 摆正（之后用户手动拖动位置，宿主不再硬拽回）。
- `attached` 下原生 Chrome 窗口有自己的标签栏和工具栏，用户可以直接用原生窗口看和操作；`browser_*` MCP 工具照常通过 CDP 控制它，内嵌面板与 `attached` 模式可随时来回切换（切换只是改 Chrome 窗口摆放位置与是否推送内嵌画面，不重启浏览器、不丢标签和登录态）。

### 6.3 `headless` 实例转窗口规则

- `browser_open(headless=true)` 只创建无界面 Chrome 进程，无原生窗口可弹。当需要让用户接管（模型调 `browser_handoff` 或用户在界面点「解锁画面操作」）时：
  - 宿主自动平滑切换：先记下当前各 tab URL 列表 → 关闭 headless 子进程 → **用同一个 `--user-data-dir` 目录**以 `headless=false` 重新拉起该实例进程（同一 `instance_id` 不变，Cookie/登录态保留；旧 `tab_id` 失效，按 URL 重开 tab 生成新 `tab_id`）→ 进入 `unlocked` 状态并让用户操作。
  - 之所以串行先关再开：同一个 `--user-data-dir` 不能被两个 Chrome 进程同时打开（SingletonLock 冲突），契约严禁双开同一 profile 目录。

### 6.4 锁定与解锁状态机（用户指定的交互，精确规则）

每个浏览器实例只有两种画面输入状态：`locked`（锁定，**初始默认**）与 `unlocked`（已解锁，用户操作中）。状态只存于宿主内存并由用户界面操作改变（`POST /api/browser/instances/{instance_id}/control`，body 为 `{"action":"unlock"}` 或 `{"action":"lock"}`）；**模型没有任何加锁/解锁工具**。

1. **`locked`（锁定态，默认；模型可用）**：
   - 画面**只显示，不响应鼠标键盘**：前端不往 `/api/browser/input` 发画面鼠标键盘事件（即使误发了，宿主 `/api/browser/input` 也会二次检查 `input_state == "unlocked"` 才转发给 Chrome，双保险）。
   - **常显透光磨砂锁定遮罩**：锁定态画面上方常显一层半透明磨砂遮罩（`bg-background/35 backdrop-blur-md`，透出模糊网页轮廓但文字清晰可读），居中蓝色锁图标与提示文案「当前窗口已锁定 · 点击解锁」，右上角另有「已锁定」小角标。
   - **点击解锁**：用户点击遮罩（或直接点击锁定画面任意位置）时，**这次点击只执行解锁，绝不穿透转发给网页**（避免误点网页按钮）。解锁后切换到 `unlocked`，遮罩消失，从下一次鼠标/键盘事件开始正常转发到该浏览器实例。
2. **`unlocked`（解锁态，用户操作中；模型调用全部快速失败）**：
   - 用户可以在内嵌画面里直接用鼠标点击/滚轮、键盘输入（含中文 IME），也可以操作浮到前台的 Chrome 原生弹窗。
   - **模型所有调用一律快速失败（精确原文）**：在该会话作用域有实例处于 `unlocked` 期间，该作用域发来的**全部 18 个 `browser_*` 工具调用**（含 `browser_list`、`browser_open` 和 `browser_handoff`）都在入口检查后立刻返回 MCP 工具错误结果（`is_error: true`），错误文本固定为：**`目前用户正在操作，请稍等`**，**绝不挂起等待、绝不执行任何 CDP 命令**。模型收到这个错误应当停手结束本轮浏览器操作，等用户交还后再继续。
   - 同时该实例顶栏持续显示高亮按钮：**「重新锁定并交还模型」**（旁边可附智能体请求原因或「用户操作中」状态灯）。
3. **重新锁定交还**：用户点下「重新锁定并交还模型」按钮（`.btn-glow` 柔和蓝色重点光按钮，解锁态顶部同时显示柔和蓝色提示条） → 调 `{"action":"lock"}` → 实例回到 `locked`（停止画面键鼠转发、恢复常显透光磨砂锁定遮罩），不再持有任何挂起锁；从这一刻起模型再次调用 `browser_*` 工具立即正常执行（无需唤醒任何阻塞任务）。
4. **清理与异常**：关闭实例、会话 reset 或宿主退出时自动销毁对应状态与未完结调用；模型工具永远无法通过参数把 `unlocked` 改回 `locked`。

## 7. 证书、密码、刷脸三类流程（人在回路标准流程）

| 步骤 | 谁来做 | 工具/通道与规则 |
| --- | --- | --- |
| 打开站点、导航、读页面文字与按钮 | 智能体 | `browser_goto`、`browser_read`、`browser_click`（DOM/ref 优先，像素坐标用于自绘控件） |
| 填账号名 | 智能体 | `browser_type` |
| **U盾证书被浏览器识别** | 主机 Chrome + 宿主 `pcscd` | 浏览器在主机原生运行，直接读系统 PC/SC 读卡器与 PKCS#11 模块；无需任何 USB 映射工具 |
| **网页弹「选择证书」原生框** | **用户（或智能体提示后用户选）** | 智能体调 `browser_handoff(reason="certificate", message="请选择本次登录的证书并确认")` → 实例切到 `unlocked` 并浮出原生窗口，用户点选后点「重新锁定并交还模型」继续 |
| **输 U盾 PIN** | **必须用户本人** | 在原生 Chrome / PKCS#11 弹出的 PIN 框里敲（不在网页密码框里输）；模型与 CDP 看不到该弹窗内容，绝不用 `browser_type` 往网页框里打 U盾 PIN；统一通过 `browser_handoff(reason="pin")` 解锁交接，输完点锁定按钮交还 |
| **网页登录密码** | 默认用户本人；可选保险柜代填 | 默认调 `browser_handoff(reason="password")`（或用户直接点锁定画面解锁）让用户在 Chrome 页面里敲，完成后点「重新锁定并交还模型」；若用户预先存了密码并同意自动填，可在 `locked` 态调 `browser_fill_password`（默认 `ask` 审批）由宿主注入 |
| **刷脸核验（手机扫码）** | **用户手机** | 智能体用 CDP 把二维码滚到屏幕中央/放大，调 `browser_handoff(reason="face", message="请用手机扫码完成刷脸")`；也可让模型先开二维码页并用 `browser_read` 监控页面是否提示过期，过期点「刷新二维码」后提示用户 |
| **刷脸核验（电脑摄像头）** | **用户本人** | 浏览器在主机可直接用摄像头：仅对用户/主人预先在 `browser.camera_allowed_origins` 里配置的精确 origin 开放 `getUserMedia`（宿主启动时用 `--use-fake-ui-for-media-stream` **绝不加**，改为提示用户在 Chrome 原生权限气泡点允许，或用本机用户级策略配置）；随后 `browser_handoff(reason="face")` 让用户面对摄像头核验 |
| 滑块/图形验证码 | **必须用户** | 自动化检测到连续失败或验证控件即 `browser_handoff(reason="captcha")`，不尝试用模型硬破解验证码 |
| 授权确认、提交、下载回单 | 智能体做普通步骤，敏感授权交人 | 普通表单智能体继续；涉及资金/法律授权确认弹窗默认 `browser_handoff(reason="confirm")`；下载目录设到 `<instance profile>/downloads`（位于 `browser-profiles` 内，受 Landlock 保护，用户可在界面导出到 workspace） |

## 8. 宿主回环管理与显示 API（非模型工具）

挂在本地回环监听器，全部遵守 `/api` 的 Host 白名单与非 GET `Content-Type: application/json` + Origin/`Sec-Fetch-Site` CSRF 规则：

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| ANY | `/api/browser/mcp` | 浏览器 MCP（rmcp Streamable HTTP），校验会话 `scope_token` 且 `kind=LocalConversation` |
| GET | `/api/browser/instances` | 界面查询全部浏览器实例（含当前会话可见标记、各 tab 摘要、控制权归属） |
| POST | `/api/browser/open` | 界面手动为某会话开实例（body `{conversation_id, url?}`） |
| GET | `/api/browser/instances/{instance_id}` | 查询单实例详情（含最新 `tabs`、`input_state`、`window_mode`、`headless`），供界面轮询或操作后刷新 |
| POST | `/api/browser/instances/{instance_id}/tabs` | 界面新建标签（body `{url?}`），返回最新实例详情；**锁定态返回 409 `{error:"当前窗口已锁定，请先点击画面解锁后再新建标签"}`** |
| POST | `/api/browser/instances/{instance_id}/tabs/{tab_id}/activate` | 界面切换标签（内部用 `Target.activateTarget`），返回最新实例详情；**锁定态返回 409 JSON 错误**（模型 MCP `browser_switch_tab` 直调 `manager.activate_tab`，不受此 HTTP 门控影响） |
| DELETE | `/api/browser/instances/{instance_id}/tabs/{tab_id}` | 界面关闭标签（最后一个自动补空白页），返回最新实例详情；**锁定态返回 409 JSON 错误** |
| POST | `/api/browser/instances/{instance_id}/navigate` | 界面导航（body `{tab_id?, url}`，URL 白名单同 `browser_goto`），返回最新实例详情；**锁定态返回 409 JSON 错误** |
| POST | `/api/browser/instances/{instance_id}/viewport` | 调整内嵌视口：body `{width, height, device_scale_factor?}`（`width`/`height` 为面板 CSS 像素、后端夹在 40–8192；`device_scale_factor` 省略默认 1.0，经有限性检查夹在 0.5–4.0）；后端 `Emulation.setDeviceMetricsOverride` 传对应 `deviceScaleFactor`（不再写死 1），推流 `Page.startScreencast` 不设固定 `maxWidth:2560` 上限以保留真实物理分辨率 |
| POST | `/api/browser/ticket` | body `{instance_id}`，返回 `{ticket, view_token, expires_in_secs}`（短时效一次性 ticket，用于内嵌画面 WebSocket 连接鉴权与 `view_token` 输入鉴权） |
| POST | `/api/browser/instances/{instance_id}/focus` | 原生窗口置前接口（保留作接口兼容/调试；**前端 `browser-panel.tsx` 已移除「弹出窗口 / 将原生浏览器窗口置前」按钮**及其 handler，原生弹窗仍由交接流程自动浮出） |
| POST | `/api/browser/instances/{instance_id}/control` | body `{"action":"unlock"}` 或 `{"action":"lock"}`（**仅本机用户界面可调**，不是 MCP 工具）：`unlock` 将实例切到 `unlocked`；`lock` 切回 `locked` 交还模型控制权。后端严格校验调用来自本机 UI（与 CSRF/会话凭据规则一致） |
| POST | `/api/browser/instances/{instance_id}/share` | body `{"conversation_id":"..."}`：用户显式把该实例共享给另一个本地会话（加进对方 scope 可见集合）；仅回环人工操作 |
| GET | `/api/browser/stream`（WebSocket） | 内嵌面板订阅指定实例当前 tab 的 screencast 帧（连接参数带一次性短时效 ticket，由界面先调 `POST /api/browser/ticket` 获取，防其他网页乱连 WS） |
| POST | `/api/browser/input` | 内嵌面板输入事件转发（body `{instance_id, tab_id?, kind: "mouse"\|"key"\|"text", ...}`；带 `view_token` 鉴权）：**服务端强制检查该实例当前 `input_state == "unlocked"` 才转发**，`locked` 下一律丢弃返回 `409`（防前端绕过错发） |
| `GET /api/browser/secrets`、`POST /api/browser/secrets`、`DELETE /api/browser/secrets/{id}` | 管理宿主密码库（`GET` 只返回 `{id, label, origin, username}` 不返回密码；`POST` body `{label, origin, username, password}`；`DELETE` 按 id 删；这些接口不在 MCP 工具里出现） |

- 密码库存储：`<数据目录>/browser/secrets.json`（0600，临时文件原子 rename；条目含 `id`、`label`、`origin`、`username` 与明文 `password`，仅宿主进程读写；基线契约是 0600 + Landlock 禁读，不依赖桌面 keyring 在线）。`browser_fill_password` 工具的参数为 `instance_id*`、`tab_id?`、`ref?`、`origin?`（缺省取当前 tab URL 的 origin），**不让模型接触 `secret_id` 或密码明文**：宿主只用密码库中 `origin` 与目标 origin **完全相等**的条目（防把 A 站密码填进钓鱼 B 站），同 origin 只有一条则直接注入，有多条则在宿主界面弹出选择框让用户选哪一条（选择框只显示 label/username，密码明文不回模型）。`GET /api/browser/secrets` 供界面展示可管理的条目列表，也只返回 `{id, label, origin, username}`。

## 9. 安全红线汇总

1. **模型改不了 Chrome 启动参数**：`browser_open` schema 只有 `url`/`headless`/`instance_id`/`display`，没有 `args`/`flags`/`executable`/`proxy`/`user_data_dir`；可执行路径与固定 flags 全由 App 控制。
2. **URL 白名单**：`browser_open`/`browser_goto`/`browser_open_tab` 只放行 `http:`、`https:`、`about:blank`（`chrome:`、`file:`、`javascript:`、`data:` 一律拒绝），防模型读本地文件或改浏览器内部设置。
3. **本机 profile 与密码库防 `local_shell` 读取**：`<数据目录>/browser-profiles/`（含 Chrome Cookies、登录态）与 `<数据目录>/browser/`（密码库）加入 `local_shell` 的 Landlock 读白名单**之外**（与 `peer/`、`infer/` 一样不授读权限），`local_fs_*` 也限在 `workspace/` 内够不到它们。
4. **跨作用域实例隔离**：MCP 每个工具调用都按 `scope_token` 查 `ScopeRegistry` 校验 `allowed_scopes`，禁止跨会话偷控他人浏览器；远端 `peer` 会话一律不挂 `/api/browser/mcp`。
5. **密码不回显**：`browser_read` 过滤所有 password 字段值；`browser_type` 对 password 字段不回显；`browser_fill_password` 只注不返且校验当前页面 origin 与密码库记录 origin 一致（防把 A 站密码填进钓鱼 B 站）；`browser_cdp` 默认全预设 `off` 且黑名单 `Runtime.evaluate` 等读值命令。
6. **U盾 PIN 不经过模型**：只走原生弹窗 + `browser_handoff` 人在回路。
7. **输入锁定双保险与模型不可解锁**：`locked` 下前端不发画面输入事件，且 `/api/browser/input` 服务端仍强制丢弃并返回错误；**此外 `locked` 下界面标签切换/新建/关闭与地址栏输入、前往按钮在前端禁用且 handler 二次检查 `inputStateRef`，后端界面 HTTP 接口（tabs/activate/navigate）同样强制检查 `instance.unlocked()`，锁定则返回 409 JSON `{error}`**（只拦界面 HTTP，不拦模型 MCP 直接调 `manager`）；切到锁定态时清空未提交地址输入并回显当前标签 URL。`unlocked` 下 MCP 所有针对该实例的工具一律返回 `目前用户正在操作，请稍等`。解锁/锁定接口只在回环管理 API 提供，不注册为 MCP 工具。

## 10. 复用评估（不造轮子核对）

- **CDP 客户端**：`chromiumoxide = "0.9"`（复用其 `Browser::connect`、`Page`、`Page::execute` 任意 CDP 命令、事件订阅；不开 `fetcher` 下载器特性）。
- **MCP 服务端**：复用 `rmcp` 的 `#[tool_router]` / `#[tool_handler]`（与 `skill`、`boxes` 的 MCP 实现同一模式），工具定义直接产出 `rmcp::model::Tool`，经 `iris.mcp` 走 `core::McpServer` 客户端连接。
- **窗口与内嵌 UI**：复用 Tauri `WebviewWindow`（仅用于可选独立面板窗口）和现有 React/shadcn 标签与按钮组件；不手写 X11 reparent、不引 CEF、不用 WebKitGTK 冒充 CDP 浏览器。
- **宿主进程与文件**：用 `tokio::process::Command` 起子进程并监听 `wait` 退出、`reqwest`（回环禁重定向）读 `/json/version`、`core` 私有文件写入（0600/0700）存密码库。

## 11. 当前实现基线、待实证项与验收

**当前实现基线（写本 PRD 时）**：
- 宿主只有单个 `main` Tauri 窗口（`WebviewUrl::External` 指向本地回环前端），无 `browser` 模块、无 `/api/browser/*`、无 `browser_*` 工具、无密码库、无 `chromiumoxide` 依赖。
- 本机 PATH（Nix profile）已有 `chromium`（实测 `Chromium 159.0.8154.58`）。

**待真机/实现时实证项（不提前当结论）**：
1. Chromium 159 在主机直接运行时加载 PKCS#11 `.so` 的具体 NSS DB 路径（`modutil -dbdir sql:...` 生效位置），以及目标 U盾型号是否在 Linux Chrome 弹原生证书/PIN 框（若厂商网页依赖专属浏览器扩展/本地控件，扩展安装与 Native Messaging 配置需按该型号实测）。
2. `chromiumoxide 0.9` 连 Chromium 159 的兼容性（Chromium 159 较新，若个别 CDP 域字段版本差异，`Page::execute` 原始 JSON 命令可兜底；需在实现第一步跑冒烟测试）。
3. `--remote-debugging-port=0` + `DevToolsActivePort` 在该 Nix Chromium 构建上的读写时序；`Browser.setWindowBounds` 在 GNOME Wayland（XWayland）下对窗口位置设置的支持程度（若 Wayland 合成器忽略绝对坐标，降级为激活窗口置前 + 用户手摆位置，不影响功能）。

**验收标准**：
1. **工具表与 MCP 下发**：`/api/browser/mcp` 暴露全部 `browser_*` 工具（原文基线计 17 个，加上 `browser_save` 共 18 个）；用真实 `rmcp` 客户端（模拟 infer 的 `McpServer` 连接）带会话 `scope_token` 列工具成功、无 token 401、用 `PeerSession` scope token 访问 403。本机会话 A2A 请求 `iris.mcp` 数组里包含 `browser` 条目，infer 合并后模型可见 `browser_*`；全部 `off` 时该条目不注入。
2. **多开与标签隔离**：会话 A、B 各 `browser_open` 创建不同 `instance_id`，进程 PID 与 `--user-data-dir` 不同，Cookie 互不可见（一个实例登录测试站写 cookie，另一个实例读不到）；每个实例开 Tab 1、2、3 共 3 个标签，`browser_tabs` 顺序与 `tab_id` 正确，切换/关闭标签行为符合契约（关最后一个自动补空白页）。
3. **跨会话权限**：B 拿 A 的 `instance_id` 调 `browser_goto`/`browser_click` 返回权限错误且 A 页面未变；A 的子代理经 `delegate` 继承父会话 scope 后能操作 A 的实例，无需重新登录；用户在界面调 `share` 后 B 才能看到。
4. **MCP 到 CDP 真链路**：对本地测试静态页执行 `browser_goto` → `browser_read` → `browser_click` → `browser_type`（含中文文本）→ `browser_read` 断言值变化；点击触发新标签后 `browser_tabs` 能看到。
5. **密码与 PIN 安全**：页面含 `type=password` 的输入框填入后，`browser_read` 输出不含其值；`browser_fill_password` 在 `standard` 下触发 `ask` 审批，执行后模型输出与日志中均无密码明文，且在 origin 不匹配的页面调用会被拒或拒绝自动匹配；`browser_cdp` 默认 `off` 调用被拒，手动开启后 `Runtime.evaluate` 仍被黑名单拒。`local_shell` 尝试 `ls <数据目录>/browser-profiles` 与 `cat browser/secrets.json` 被 Landlock 拒绝。
6. **锁定/解锁与模型互斥验收（精确对应交互规则）**：
   - 新实例默认 `input_state="locked"`：前端显示锁定态，`locked` 下直接调 `/api/browser/input` 发鼠标键盘返回非 2xx（409）且网页未收到输入。
   - 模拟点击遮罩发 `unlock`：实例切到 `unlocked`，且解锁那一次点击不产生任何 CDP `Input.*` 事件（网页按钮未被误触）；解锁后再发输入事件能正常到达网页。
   - 在 `unlocked` 期间，用真实 `rmcp` 客户端从该会话作用域依次调用**全部 18 个 `browser_*` 工具**（含 `browser_list` 与 `browser_open`）：每一个都在 200ms 内立即返回 `is_error=true`（不阻塞挂起），且错误文本精确包含原文 `目前用户正在操作，请稍等`，实例页面状态未发生任何 CDP 改动。
   - 点击「重新锁定并交还模型」（发 `lock`）后回到 `locked`，再次调用 `browser_goto`/`browser_click`/`browser_read` 立即恢复正常执行。
   - 模型在 `locked` 下调 `browser_handoff(reason="pin")` 会切到 `unlocked` 并立即返回不挂起，随后模型立即再调其他 `browser_*` 得到「请稍等」错误，直到用户发 `lock` 才恢复；`headless=true` 实例交接时平滑切为可视窗口且 `instance_id` 不变。
7. **URL 与启动参数红线**：传 `file:///etc/passwd`、`javascript:...` 或试图塞未声明的 `args` 字段均报参数错误；进程命令行含 `--user-data-dir=<数据目录>/browser-profiles/<id>` 与 `--remote-debugging-port=0`，不含 `--no-sandbox`。
