> 性质：历史实现方案与参考细节（非 PRD）。未来重立项时产品需求以 `docs/prd/irisos.md` 为准；本文件保留早期 systemd 拓扑与部署经验，仅供未来重设计参考，不代表当前代码承诺。与代码现状冲突时，以代码和最新审计为准。
>
> 本文件由原 `docs/prd/irisos.md` 拆分而来：产品需求留在 `docs/prd/irisos.md`，历史实现细节原样保留于本文件。
# irisOS 历史实现方案与部署细节（技术参考）

> 状态：**暂缓实现，只保留 PRD 文档**。按 Ruofeng 决定（2026-12），irisOS 当前的实现代码与构建/部署/验收脚本已全部从仓库移除，后续优先做好 `iris-app`（含 boxes 薄沙箱连接器改造），未来需要操作系统形态时**再按本文重新立项实现**。
> 本文合并原 `docs/guide/irisos.md`、`irisos/README.md` 与 `docs/plan/irisos-todo.md` 的有效设计要点；具体已删除文件可通过 git 历史查阅（删除前基线 `f337daf`）。

## 1. 产品定位

irisOS 是 the-iris 的操作系统发行形态设想：把智能体运行时、终端外壳与沙箱环境打包成一个开箱即用的不可变桌面/服务器系统。当时选型的基线是 **Fedora bootc 45（不可变 OS）**，各组件编译为独立二进制放进 `/usr/bin`，用 systemd 编排生命周期；历史验证机上曾跑通过开机自启、配置下发、真实模型推理与真机镜像验证。

## 2. 架构设想（未来重新实现时的参考起点）

### 2.1 进程与 systemd 拓扑（历史方案）

- 一个系统级服务：`iris-infer.service`（独立系统用户 `iris-infer` 运行，持模型 API 凭据）。
- 三个桌面用户级服务（主用户 `iris` 的 `systemd --user` 下）：`iris-skill`、`iris-khala`、`iris-boxes`。跨 uid 通过 UDS 套接字通信，放在共享目录（如 `/run/iris/sockets`，组 `iris-services`，目录带 setgid+sticky、套接字 `0660`），服务端按连接方 `SO_PEERCRED` uid 鉴权。
- 登录 shell：主用户与 `root` 默认登录 shell 为 `/usr/bin/irish`；break-glass 管理员账号（如 `iris-admin`）保留 `/bin/bash` 以便救援。
- 凭据边界：API key 通过 systemd credentials 传给系统级 `iris-infer.service`，**不写进镜像、不落在普通可读配置文件里**；配置文件不直接写 `api_key`（只写凭据名/变量引用）。

### 2.2 单一配置源与渲染（历史方案，未来需按连接器重设计）

- 历史方案：仓库/机器上的 `irisos.toml` 是唯一配置源，由配置渲染脚本把它渲染成 `/etc/systemd/.../10-config.conf` drop-in 与 `irish` 的 `/etc/profile.d/60-iris-irish.sh`，各 Rust 进程只读自己的 `IRIS_*__*` 环境变量，不直接读 TOML。
- 未来重实现时的差异：boxes 已改为**薄沙箱连接器**（沙箱 = 名字 + `command` 连接命令行，可选自定义复制命令），irisOS 不再需要「镜像归档自动导入 + 一租户一容器 + TTL 回收」逻辑。沙箱可以直接在 `irisos` 配置里声明 `[sandboxes.<名字>] command = "..."`，甚至用 Quadlet（`*.container` systemd 单元）声明常驻 rootless Podman 容器，boxes 只配 `podman exec -i <容器名>` 连进去。

### 2.3 沙箱未来接法

- 两种可选基线（对应主人在二次调研评审中的倾向）：
  - 默认本地 `sh`（在指定用户权限下执行，最轻、零容器依赖）；
  - 需要容器隔离时由 systemd Quadlet 预起 rootless 受限容器，boxes 沙箱条目 `command = "podman exec -i <quadlet 容器名>"`。boxes 不自己建删容器。

## 3. 未来 milestone 设想（原 `docs/plan/irisos-todo.md` 四项保留）

1. **终端视觉与交互观感**：irish TUI 亮/暗主题跟随终端（兼容 `NO_COLOR` 与 256 色/真彩退化）、流式增量刷新与 CJK/长行折行、模型思考状态提示（不泄思考内容）、`:`（沙箱）/`::`（本机）双引导符视觉区分、集中样式 token；验收用可注入终端宽度/主题的渲染快照测试。
2. **`::` 本机智能体的用户态 systemd 运维技能**：把 `systemctl --user` 的 service/socket/timer 管理、journal 查询、受控目录下 unit 模板编辑做成技能包/工具接入 `::` 本机渠道；边界为不动 `ssh` 与 iris 自身关键单元、危险操作需确认与审计、优先用现成 DBus crate（如 `zbus`）或官方 `systemctl` 而不自写 DBus 协议。
3. **A2A 对外入口自签名 TLS**：从配置/凭据读 cert+key（`0600`），支持自签 CA + 服务端叶子证书、轮换与到期提示；卡片 `supportedInterfaces` URL 切 `https://`；优先复用 `rustls`/`axum-server` 与 `a2a-*` 官方 TLS 能力；证书信任指纹可导出。
4. **防火墙默认策略**：入站默认只放行必要端口（如按需 `sshd`）其余关闭，出站最小化，与 `irisos.toml` 单源配置联动渲染 `nftables` 或 `firewalld` 规则并幂等 reload；明确 rootless 容器网络与宿主防火墙规则的关系。

## 4. 历史工程经验（以后重新写部署代码时少踩坑）

- **套接字目录权限**：共享套接字目录需要同时保留 setgid 与 sticky（历史值 `3775` 或 `1770`/`3770` 需按组模型验证）——曾把权限误改成丢 setgid 导致跨 UID 套接字组继承失效，踩过真机冒烟坑。
- **SELinux 与 rootless Podman**：沙箱 bind 挂载需考虑 `:Z` 重标签（若未来用 Quadlet 容器同样如此）；systemd 单元不要给 rootless Podman 客户端乱加阻断 user namespace 的加固参数。
- **不可变镜像基础镜像固定 digest**：bootc `BASE_IMAGE` 固定 `@sha256:` digest，构建期拒绝漂移标签。
- **配置校验前置**：TOML 渲染前严格拒绝明文 `api_key`、控制字符注入和非法沙箱/租户名；systemd drop-in 字符串正确转义。
- **首次启动凭据顺序**：未注入模型 API 凭据前 `infer` 启动会失败，需要首次启动 provisioning 或按需拉起顺序设计，避免 systemd 无限重启循环。

## 5. 重新立项实现时的验收原则

未来恢复实现时，必须同步提供：构建/部署代码、单元测试与静态检查、纳入仓库一键验证脚本（当前 `scripts/verify.sh` 已移除 irisOS 代码步骤）、以及真机或虚拟机的端到端验证脚本，不再把未验收的脚本当作已就绪产品。
