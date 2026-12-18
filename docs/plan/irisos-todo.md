# irisOS TODO Milestone：观感、`::` 的 systemd 运维技能、A2A 自签 TLS 与防火墙

基线：`master` `f44cf6c`（irisOS 启动、provision、五服务、UDS/对外 HTTP、卡片 CRUD、
boxes 沙箱、真实模型推理与 bootc 真机验证已跑通，见 [`docs/audit/current-version.md`](../audit/current-version.md)）。
本 milestone 是下一阶段 TODO；实现时遵守 [`AGENTS.md`](../../AGENTS.md) 的「不造轮子」
与「不设推理硬上限」原则，每一项完成时补测试、文档、渲染器（若加配置）与 `irisos/bootc-verify`
验收。

## 1. 视觉效果提升

- [ ] irish TUI 主题与配色：亮/暗主题自动跟随终端，提示符/状态栏/回答块/工具调用/错误与取
  消信息的层级与对比度，支持 `NO_COLOR` 与 256 色/真彩色退化。
- [ ] 输出排版：流式文本的增量刷新与稳定光标、markdown/代码块/表格/长行折行、窄终端自适应、
  CJK 宽度与双宽字符对齐。
- [ ] 交互反馈：模型思考时的状态提示（不泄思考内容）、工具调用进度、超时/取消/重试的
  可见提示，与 `:`（沙盒）/`::`（本机）双引导符的视觉区分。
- [ ] 语义一致的样式 token（颜色/间距/符号）集中定义，供 TUI 与未来界面复用；不引入重复的
  样式硬编码。
- [ ] 验收：可注入终端宽度/主题的渲染快照测试（无真实 PTY 也能跑）+ 真机 VM 视觉验收清单
  （开机登录、`irish -c`/`-p`、交互、`: `/`::`、取消与错误）。

## 2. `::` 本机智能体的用户态 systemd 运维技能

目标：把用户态 systemd 的 service/socket/timer 运维以**技能（skill）+ 工具**的形式接入
`::`（本机）渠道，让 `::` 智能体能用自然语言定制化地运维整个操作系统。

- [ ] 设计与边界：`::` 仍只走本机 shell/irish host MCP；新增的 systemd 能力以技能包
  （`IRIS_SKILL__ROOTS` 下的 `SKILL.md` + 参考/脚本）和/或 irish host MCP 工具形式提供，
  不把任何写操作绑进 infer 全局 `default_mcp`。
- [ ] 能力面：查询与操作用户态单元（`list`/`status`/`show`/`start`/`stop`/`restart`/
  `enable`/`disable`）、socket 与 timer（列出、触发、启停）、`daemon-reload`、查询 journal
  日志、创建/修改/删除受控目录下的 unit 文件模板、启动临时/常量服务。
- [ ] 安全与可审计：白名单/受保护单元（不动 `ssh` 与 iris 自身关键单元）、危险操作（stop/
  disable/修改 unit 文件）限定目录与确认/审计记录；凭据不入日志；只允许用户态单元，系统级
  单元需显式受控授权（sudo/Polkit 边界写清）。
- [ ] 上游复用评估：优先用已有 systemd DBus API crate（如 `zbus`/`systemd-manager` 等）或
  官方 `systemctl --user` 接口；不手写 DBus 协议；在文档与提交信息里写明评估过程。
- [ ] 配合 `provision.sh`/`irisos.toml`：可选的技能根与默认 `::` 工具策略配置，渲染器严格
  校验新字段；不破坏现有 `irisos.toml`。
- [ ] 验收：在 bootc 真机上用 `::` 自然语言创建→启用→触发→查看 user service/timer→
  停用删除，并验证越权/白名单拒绝；模拟 systemctl 的测试覆盖错误路径与输出。

## 3. A2A 自签名 TLS

- [ ] 对外 HTTP 入口可选 TLS：从配置/凭证读 cert+key（文件权限 0600、不写进镜像与日志），
  未配置时保持现有明文行为（仅本机/内网）；渲染器与 `provision.sh` 支持生成/安装自签证书
  （或读 systemd credentials），支持轮换与到期提示。
- [ ] 证书载体：自签 CA + 服务端叶子证书，提供指纹/导出的信任方式给外部 A2A 客户端
  （irish/khala 仍走 UDS 不受影响）；卡片 `supportedInterfaces` 的 URL 随 TLS 切换为
  `https://`；开启 TLS 时对 `public_url`/配置校验保持一致。
- [ ] 复用评估：优先用 rustls/axum-server 的现有 TLS 接入与官方 SDK 的 TLS 能力，不新造证书
  管理模块；确认 `a2a-server-lf`/`a2a-client-lf` 当前版本对 TLS feature 的支持情况。
- [ ] 验收：自签 CA 下官方客户端/curl 校验通过；错 CA/过期/主机名不符被拒；TLS 开启后
  `/healthz`、`/cards`、A2A、REST 全链路测试与真机验证；明文模式回归不受影响。

## 4. 防火墙配置

- [ ] 默认策略：只放行 sshd（按需）、关闭其它入站；对外 HTTP 默认仅监听 `127.0.0.1` 或显式
  开启时配套放行规则；出站默认最小集（模型网关、镜像仓库按需），与 `irisos.toml` 的单源
  配置一致。
- [ ] 实现载体：镜像内置 `firewalld` 或 `nftables` 的 irisOS 基础策略 + `provision.sh` 按
  `irisos.toml`（如 `[firewall]` 段或与 `infer.http.listen` 联动）渲染规则并 reload；容器
  （rootless Podman/slirp）与宿主规则的交互写清；渲染器严格校验新字段。
- [ ] 可观测：`firewall-cmd --list-all`/`nft list ruleset` 可核对，provision 幂等，不依赖网络；
  变更后给出验收命令。
- [ ] 验收：bootc 真机端口矩阵验证（入站允许/拒绝、TLS 对外入口、容器内网络策略、重启后
  持久生效）；静态单测覆盖渲染与规则生成；文档与 `irisos/bootc-verify` 检查项同步。

## 交付方式

四个方向可并行推进，但每一项必须带：代码/配置与测试、`docs/design/config.md` 与使用指南同步、
`irisos/render-config.py` 校验（若加字段）、`irisos/tests` 静态测试、`scripts/verify.sh` 全门禁、
必要时 bootc 真机验证与 `docs/audit/current-version.md` 记录。
