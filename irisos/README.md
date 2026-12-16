# irisOS 部署与镜像打包

本目录存放 irisOS 的部署文件：Fedora bootc 45 基础镜像的 `Containerfile`、systemd 系统/用户单元、sysusers/tmpfiles 与首次启动 provisioning 脚本。

irisOS 用 systemd 把各进程编排在一起：每个 crate 一个进程、一个单元。部署配置的唯一来源是仓库根的 `irisos.toml`（字段全集见 `irisos.example.toml`）；`provision.sh` 用 `irisos/render-config.py` 把它渲染成各服务的 systemd drop-in（`/etc/systemd/.../10-config.conf`）与 `irish` 的 `/etc/profile.d/60-iris-irish.sh`，进程本身仍然只从环境变量读配置。完整变量表见 [`docs/design/config.md`](../docs/design/config.md)。

依据：`docs/research/overview.md` 的 2026-12-15 决策记录与 `docs/research/irisos.md` 的详细草案/风险。

当前状态（重要）：

- 这些部署文件已做静态校验；镜像构建与 `bootc container lint` 在容器里做过（见下），但**没有在 bootc 主机上启动或安装验证过**。
- 工作区已实现 `core`、`infer`、`skill`、`boxes`、`khala` 与 shell 化的 `irish`（brush）。
- 2026-12-15 验证：`podman build -f irisos/Containerfile -t localhost/irisos:dev irisos/`
  成功（`bootc container lint` 11 通过 / 3 警告）。`bootc-image-builder` 在当前
  toolbx 里跑不了（需 rootful podman，而 rootful podman 需要 session D-Bus），
  所以改用 Fedora Cloud 45 镜像在 libvirt（`qemu:///session`，user 网络）起 VM，
  cloud-init 拉取二进制与配置、跑 `provision.sh`：provision 返回 0，
  `iris-infer` 与 `iris-skill`/`iris-khala`/`iris-boxes` 四个服务 active，
  `/.well-known/agent-card.json`（默认卡片 `iris`）返回正常，`iris` 的登录 shell 是
  `/usr/bin/irish` 且 `irish -c` 可用。bootc 镜像本身的启动未验证。
- 2026-12-16 再验证：用真实模型端点（OpenAI 兼容 + SSE）跑通推理链路——
  JSON-RPC `SendMessage` 与 `irish -p '你好'` 都返回了模型回答。跨 UID 通道
  用 `/run/iris/sockets`（0660，`iris-services` 组）配置用户 MCP 服务的 socket。
- 镜像、仓库、内核 cmdline 中都不包含任何密钥。密钥只通过 systemd credentials 交给 `iris-infer.service`。

## 1. 目录与安装位置

| 仓库路径 | 镜像内路径 | 说明 |
| --- | --- | --- |
| `irisos/Containerfile` | - | Fedora bootc 45 派生镜像定义；构建上下文为 `irisos/` |
| `irisos/dist/*`（构建时生成，不入库） | `/usr/bin/{irish,khala,infer,skill,boxes}` | 五个服务/工具二进制 |
| `irisos/systemd/system/iris-infer.service` | `/usr/lib/systemd/system/iris-infer.service` | 系统服务；唯一持有 provider API key |
| `irisos/systemd/user/iris-skill.service` | `/usr/lib/systemd/user/iris-skill.service` | 用户服务（`systemd --user`） |
| `irisos/systemd/user/iris-khala.service` | `/usr/lib/systemd/user/iris-khala.service` | 用户服务（`systemd --user`） |
| `irisos/systemd/user/iris-boxes.service` | `/usr/lib/systemd/user/iris-boxes.service` | 用户服务；依赖用户级 rootless `podman.socket` |
| `irisos/sysusers/iris.conf` | `/usr/lib/sysusers.d/iris.conf` | 系统用户 `iris-infer` 与共享组 `iris-services`（不创建人类用户） |
| `irisos/tmpfiles/iris.conf` | `/usr/lib/tmpfiles.d/iris.conf` | `/var/lib/iris`、`/var/lib/iris/credstore` 与跨 UID 共享目录 `/run/iris/sockets`（2775 setgid root:iris-services，组要可写） |
| `irisos/provision.sh` | `/usr/libexec/irisos/provision.sh` | 首次启动 provisioning（不自动执行，手动以 root 运行；把 irisos.toml 渲染成 systemd 配置） |
| `irisos/render-config.py` | `/usr/libexec/irisos/render-config.py` | 把 `irisos.toml` 渲染成各单元 `10-config.conf` 与 irish profile 脚本 |
| `irisos.toml`（仓库根，gitignore） | `/usr/libexec/irisos/irisos.toml`（构建时剥离 `api_key`） | 部署配置唯一来源 |

## 2. 关键设计决定

- **基础镜像**：Fedora bootc 45（`quay.io/fedora/fedora-bootc:45`）。正式构建必须固定 digest；`Containerfile` 里的 tag 只是可替换占位（可用 `--build-arg BASE_IMAGE=...` 覆盖）。
- **服务形态**：二进制直接放 `/usr/bin`，随 OS 镜像原子升级/回滚，不在构建期嵌套 `podman pull/build`。`infer` 是系统服务；`skill`、`khala`、`boxes` 是主用户 `iris` 的 `systemd --user` 服务（配合 linger）；`irish` 不是常驻服务，而是登录 shell。
- **配置来源是 `irisos.toml`，运行时仍是环境变量**：每个 crate 仍只读自己的 `IRIS_<CRATE>__<键>` 环境变量；`irisos.toml` 由 `irisos/render-config.py` 翻译成 systemd drop-in（模块默认值仍写在单元 `Environment=` 里，drop-in 覆盖它）。uid 可以用符号 `"root"`/`"primary"`/`"breakglass"`/`"infer"`，渲染时按本机实际 uid 替换。`provider.api_key` 永远不会写进生成的 drop-in 或镜像，只用于本地测试 VM 注入和 `provision.sh --api-key-file`。改配置 = 改 `irisos.toml` 后重跑 `provision.sh --config-file <path>`（或重烘镜像）。完整变量表见 [`docs/design/config.md`](../docs/design/config.md)。
- **本机 A2A 入口**：`infer` 的公开本机入口是 UDS `/run/iris/sockets/infer.sock`（0660，共享组 `iris-services`）。`irish`（默认）、`khala`（`IRIS_KHALA__A2A__SOCKET`）与任何本机程序都走它；连接方按 `SO_PEERCRED` 的 uid 认证为 `IRIS_INFER__CLIENTS` 里的客户端（`uids` 由 provision 的 drop-in 补上），不需要 bearer token。所以现在唯一的 token 就是 provider API key。
- **密钥隔离**：只有 `iris-infer.service` 持有上游 provider API key，通过 systemd encrypted credential 注入：`LoadCredentialEncrypted=iris-infer-api-key:/var/lib/iris/credstore/iris-infer-api-key`，并设 `Environment=IRIS_API_KEY_FILE=%d/iris-infer-api-key`。密文放 `/var/lib/iris/credstore/`（0600 root:root；`/var` 不随 rollback 回滚）。`irish`、`khala`、`skill`、`boxes` 都不持有 provider key；它们之间的本机 A2A 也不需要任何 token（见上一条）。
- **默认 shell**：`iris` 与 `root` 的登录 shell 都是 `/usr/bin/irish`（含串口登录），且 `/etc/shells` 包含它；break-glass 管理员 `iris-admin` 保留 `/bin/bash` 作为退路。按决策，`irish` 必须自身 shell 化并兼容登录 shell，**不使用 bash 分发包装器**。
- **人类用户不进镜像**：`iris` 与 `iris-admin` 由首次启动 `provision.sh` 创建（避免 `/etc/passwd` 合并/UID 漂移）；系统用户 `iris-infer` 用 `sysusers.d`（静态系统用户，便于稳定 UID 与 `/var/lib/iris-infer` 持久状态，未用 `DynamicUser=`）；`iris-infer.service` 的 `StateDirectory=/var/lib/iris-infer`、`RuntimeDirectory=/run/iris-infer` 由 systemd 管理。
- **bootc 约定**：镜像构建期只 `systemctl enable iris-infer.service`（以及 `sshd.service`），不 `start`；用户单元在 provisioning 中启用；最后执行 `bootc container lint`；不在构建期 `chcon`（SELinux 标签由 bootc 按策略生成）。不设 `iris-kargs.service` oneshot 服务，也不再用内核启动参数传配置（配置来自 `irisos.toml`）。

## 3. 构建镜像

### 3.1 准备二进制

项目规则要求先进入 nix devShell 构建：

```sh
nix develop
cargo build --release
install -Dm0755 target/release/irish    irisos/dist/irish
install -Dm0755 target/release/khala    irisos/dist/khala
install -Dm0755 target/release/infer    irisos/dist/infer
install -Dm0755 target/release/skill    irisos/dist/skill
install -Dm0755 target/release/boxes irisos/dist/boxes
```

`irisos/dist/` 已被 `irisos/.gitignore` 忽略，不入库。

本地部署配置的唯一来源是仓库根的 `irisos.toml`（已加入 `.gitignore`，字段全集示例见 `irisos.example.toml`）：

```sh
cp irisos.example.toml irisos.toml
# 编辑 irisos.toml：模型端点、provider、各集成、uid 授权等
```

- 构建镜像时，`.agents/skills/irisos-build`（或手动 `irisos/render-config.py --config irisos.toml --strip-secrets irisos/dist/irisos.toml`）会校验它并生成**不含 `api_key`** 的副本，Containerfile 把这个副本装进 `/usr/libexec/irisos/irisos.toml`。
- 本地测试 VM：`irisos/dist/vm/boot.sh` 读取 `provider.api_key` 写成 `vm-api-key.txt`，同时把剥离 `api_key` 的 `vm-config.toml` 送进 VM；VM 里的 `provision.sh --config-file /root/irisos.toml` 先安装无密钥副本，再渲染所有 systemd drop-in，并用 `systemd-creds encrypt` 注入 key。
- 没有 `irisos.toml` 时 `provision.sh` 退回单元内置默认配置；镜像构建则在 `COPY dist/irisos.toml` 这一步要求先由构建 skill 生成。密钥不进 git、镜像、staging 包或二进制。

**glibc/架构风险**：nix devShell 产出的动态链接二进制使用 nix 的 glibc/动态库，可能无法在 Fedora bootc 45 上运行。`Containerfile` 安装 `patchelf`，按构建容器架构（`uname -m`）把五个二进制的解释器与 RPATH 改回系统路径：x86_64 用 `/lib64/ld-linux-x86-64.so.2`，aarch64 用 `/lib64/ld-linux-aarch64.so.1`，其他架构构建直接报错；RPATH 统一 `/lib64:/usr/lib64`（2026-12-16 在 Fedora 45 容器里验证 x86_64 可运行）。

### 3.2 固定 base digest 并构建

推荐直接使用 skill（用户只需提供 `irisos.toml`）：

```sh
bash .agents/skills/irisos-build/scripts/build.sh
# 可选：TAG=irisos:dev BASE_IMAGE=quay.io/fedora/fedora-bootc@sha256:<digest>
```

脚本会校验 `irisos.toml`、生成无密钥的 `irisos/dist/irisos.toml`、构建并安装五个二进制，再执行 `podman build`。手动等价步骤：

```sh
skopeo inspect docker://quay.io/fedora/fedora-bootc:45 | jq -r .Digest
# 把上面的 digest 代入，下面只是示例：
#   quay.io/fedora/fedora-bootc@sha256:<digest>

python3 irisos/render-config.py --config irisos.toml --strip-secrets irisos/dist/irisos.toml
podman build -f irisos/Containerfile -t irisos:dev irisos/
# 或：
podman build -f irisos/Containerfile \
  --build-arg BASE_IMAGE=quay.io/fedora/fedora-bootc@sha256:<digest> \
  -t irisos:dev irisos/
```

`Containerfile` 最后会运行 `bootc container lint`。构建与 lint 曾在容器里执行过（见下节与「校验与未验证项」）；bootc 主机的安装与启动未验证。

### 3.3 安装

用 `bootc install`（`to-filesystem` / `to-disk` 等子命令，具体参数以目标机上 `bootc install --help` 为准）或 `bootc-image-builder` 安装镜像。不要在 `Containerfile` 构建期嵌套 Podman 拉取/构建镜像。

首次启动后，通过控制台或安装器注入的 root SSH 公钥登录（root 登录 shell 是 `/usr/bin/irish`；镜像没有内置密码或 SSH 密钥），运行首次启动 provisioning：

```sh
sudo /usr/libexec/irisos/provision.sh
```

也可以在仓库里直接运行 `sudo ./irisos/provision.sh`；脚本幂等，可重复执行。

## 4. 首次启动 provisioning

`provision.sh` 以 root 在已启动的 irisOS 上运行，执行：

1. 确保 `/etc/shells` 包含 `/usr/bin/irish`。
2. 应用 `systemd-sysusers`，确认系统用户 `iris-infer` 与共享组 `iris-services`（把 `iris-infer` 与主用户 `iris` 加入该组），创建共享套接字目录 `/run/iris/sockets`（root:iris-services，见 §4.2），并创建/修正 `/var/lib/iris`（0755 root:root）与 `/var/lib/iris/credstore`（0700 root:root）。
3. 创建/修正主用户 `iris`（`useradd -m -s /usr/bin/irish iris`；已存在则确保 shell 为 `/usr/bin/irish`），并确保 `/etc/subuid`、`/etc/subgid` 有 rootless Podman 需要的范围（Fedora 的 `useradd` 默认自动分配；脚本会检查并在缺失时用 `usermod --add-subuids/--add-subgids` 兜底）。
4. 创建/修正 break-glass 管理员 `iris-admin`（shell `/bin/bash`，加入 `wheel` 组，作为退路）；root 的登录 shell 也设为 `/usr/bin/irish`。
5. 可选安装 SSH 公钥（`--ssh-key-file`）。
6. 删掉旧版（bearer token 接线）留下的文件：`/etc/iris/a2a-token`、`/etc/iris/a2a.env`、`/etc/iris/boxes.env`、`/etc/profile.d/iris-a2a.sh`、`/var/lib/iris/credstore/iris-infer-client-iris`（存在才删，幂等）。
7. 如果有 `irisos.toml`：把无密钥副本保存到 `/etc/irisos/irisos.toml`，用 `/usr/libexec/irisos/render-config.py` 按本机实际 uid 渲染 `/etc/systemd/system/iris-infer.service.d/10-config.conf`、`/etc/systemd/user/iris-{boxes,skill,khala}.service.d/10-config.conf` 与 `/etc/profile.d/60-iris-irish.sh`；同时写 `10-user-manager.conf`（依赖 `user@<uid>.service`）。没有 `irisos.toml` 时退回旧的内置 uid drop-in（`20-local-client.conf`、`10-tenants.conf`）。
8. 在 `systemctl --user enable --now` 之前完成用户 drop-in（若使用 `irisos.toml` 则第 7 步已写 `10-config.conf`，详见 §4.1）。
9. 开启 `loginctl enable-linger iris`，启动 `user@<uid>.service`，以 `iris` 执行 `systemctl --user daemon-reload`（读到第 7/8 步的 drop-in），然后启用 `podman.socket`、`iris-skill.service`、`iris-khala.service`、`iris-boxes.service` 并立即启动。
10. 注入 API key：如果 `--api-key-file` 未提供且 credstore 已有密文则保留并重启 `iris-infer.service`；否则在交互终端提示输入（不回显）或提示手动命令；成功写入后 `chmod 0600` 并重启 `iris-infer.service`（此时第 7 步的 drop-in 已 reload）。
11. 最后打印验收命令。

注意：首次启动时如果还没有注入凭证，`iris-infer.service` 会因 `LoadCredentialEncrypted` 找不到密文而启动失败（systemd 会按启动限制重试后停止）；`provision.sh` 写入密文并 `systemctl restart` 后再正常启动。旧版 A2A token 与 `/etc/profile.d/iris-a2a.sh` 在第 6 步被删；现在唯一生成的 `/etc/profile.d` 文件是第 7 步的 `60-iris-irish.sh`（只含 `IRIS_IRISH__*` 配置，不含密钥）。

选项：

| 选项 | 作用 |
| --- | --- |
| `--config-file <path>` | 安装并应用 `irisos.toml`（剥离 `api_key` 后保存到 `/etc/irisos/irisos.toml`，渲染各单元 drop-in 与 irish profile 脚本）。不给时若已有 `/etc/irisos/irisos.toml` 或镜像内置了 `/usr/libexec/irisos/irisos.toml` 则自动使用。 |
| `--api-key-file <path>` | 从文件读取 provider API key（去行尾 CR/LF），用 `systemd-creds encrypt --name=iris-infer-api-key - ...` 加密写入 `/var/lib/iris/credstore/iris-infer-api-key`，并重启 `iris-infer.service`。再次提供即轮换。 |
| `--ssh-key-file <path>` | 把 OpenSSH 公钥（可多行）幂等写入 `iris` 与 `iris-admin` 的 `~/.ssh/authorized_keys`（0600，`restorecon` 如可用）。 |
| `-h`, `--help` | 显示帮助。 |

环境变量可覆盖 `PRIMARY_USER`（默认 `iris`）、`BREAKGLASS_USER`（默认 `iris-admin`）、`IRIS_SUBID_START`（默认 `524288`）、`IRIS_SUBID_COUNT`（默认 `65536`）。

脚本不设置任何用户密码；登录前请用 `passwd iris` / `passwd iris-admin` 设置密码，或用 `--ssh-key-file` 安装公钥。不要用 `bash -x` 运行脚本，避免泄露密钥。

### 4.1 本机 UDS 入口与 uid 授权（配置渲染）

`infer` 与客户端（`irish`、`khala`、任何本机程序）之间不再有 bearer token：本机 A2A 走 `infer` 的 Unix socket 入口 `/run/iris/sockets/infer.sock`（0660，共享组 `iris-services`，见 §4.2），连接方按 `SO_PEERCRED` 的 uid 认证为 `IRIS_INFER__CLIENTS` 里的客户端。`irish` 默认就用这个 socket；`khala` 由配置渲染的 `IRIS_KHALA__A2A__SOCKET` 指向它。

**配置来源**是 `irisos.toml`：`provision.sh` 调用 `render-config.py` 生成 drop-in，uid 每次从系统解析，不写死：

| 位置 | 内容 | 谁读 |
| --- | --- | --- |
| `/etc/systemd/system/iris-infer.service.d/10-user-manager.conf` | `After=`/`Wants=` `user@<uid>.service`，让 infer 依赖主用户的用户管理器 | systemd PID 1 |
| `/etc/systemd/system/iris-infer.service.d/10-config.conf` | 从 `irisos.toml` 渲染的全部 infer/provider/clients/agents/MCP 白名单配置（`IRIS_INFER__CLIENTS` 的 uid 已按本机解析） | `iris-infer.service` |
| `/etc/systemd/user/iris-{boxes,skill,khala}.service.d/10-config.conf` | 从 `irisos.toml` 对应段落渲染的配置（boxes 的 `IRIS_BOXES__TENANTS`、skill roots、khala A2A 等） | 三个用户服务 |
| `/etc/profile.d/60-iris-irish.sh` | 从 `irisos.toml` 的 `[irish]` 渲染的 `IRIS_IRISH__*` export | 登录 shell（`irish`） |
| `/etc/irisos/irisos.toml` | 无 `api_key` 的配置副本（`provision.sh` 从镜像内置副本或 `--config-file` 安装） | `render-config.py` 的输入 |

- 如果 `IRIS_INFER__CLIENTS` 或 `IRIS_BOXES__TENANTS` 的 `uids` 写符号（`"root"`/`"primary"`/`"breakglass"`/`"infer"`），渲染时替换成本机实际 uid；写数字则原样使用。
- 没有 `irisos.toml` 时退回旧行为：provision 写 `20-local-client.conf` 与 `/etc/systemd/user/iris-boxes.service.d/10-tenants.conf`。使用 `irisos.toml` 时这两个旧 drop-in 会被删除，避免覆盖 `10-config.conf`。
- `/etc/iris/*.env` 仍然不使用；旧版 `a2a-token`、`a2a.env`、`boxes.env` 与 `/etc/profile.d/iris-a2a.sh` 会被 provision 删掉（当前唯一的 profile.d 文件是从 `irisos.toml` 生成的 `60-iris-irish.sh`）。
- 只有 provider API key 是密钥（见 §6，`LoadCredentialEncrypted` 注入 `iris-infer.service`）；`irisos.toml` 里的 `provider.api_key` 只用于本地测试 VM，不会进入生成的 drop-in、无密钥副本或镜像。
- 本机客户端必须命中 `uids`（或带 token）：不在 `CLIENTS` 里、也没有 token 的连接会被拒。默认配置包含 root、主用户、`iris-admin` 与 `iris-infer`。换了主用户或 uid 变了，重跑 `provision.sh` 重新渲染。
- 镜像构建时用 `patchelf` 按架构把 nix 产物的解释器/RPATH 改回系统路径；否则在 Fedora 上因 `/nix/store` 不存在而跑不起来。

### 4.2 跨 UID 通道：`/run/iris/sockets` 与 `iris-services` 组

系统级 `iris-infer`（UID `iris-infer`）要用用户级 MCP 服务（UID `iris`），需要一个两者都能通过的目录与共享组：

| 项 | 值 |
| --- | --- |
| 共享组 | `iris-services`（`irisos/sysusers/iris.conf` 创建；`provision.sh` 把 `iris` 与 `iris-infer` 都加入） |
| 共享目录 | `/run/iris/sockets`（`tmpfiles.d` 与 `provision.sh` 创建为 2775 setgid root:iris-services；组可写才允许组内服务自己在里面创建套接字，setgid 让新建套接字继承属组 `iris-services`） |
| 套接字权限 | 各服务单元里的 `IRIS_*__SOCKET_MODE=0660` 与 `IRIS_*__SOCKET_GROUP=iris-services`；节点套接字同理，目录权限需可穿过时 `IRIS_KHALA__NODE_SOCKET_DIR_MODE=0750` |

单元里的对应变量：

- `iris-infer.service`：`IRIS_INFER__SOCKET=/run/iris/sockets/infer.sock`、`IRIS_INFER__SOCKET_MODE=0660`、`IRIS_INFER__SOCKET_GROUP=iris-services`（本机 A2A 入口，见 §4.1）；
- `iris-boxes.service`：`IRIS_BOXES__SOCKET_DIR=/run/iris/sockets`、`IRIS_BOXES__SOCKET_MODE=0660`、`IRIS_BOXES__SOCKET_GROUP=iris-services`；
- `iris-skill.service`：`IRIS_SKILL__SOCKET_DIR=/run/iris/sockets`、`IRIS_SKILL__SOCKET_MODE=0660`、`IRIS_SKILL__SOCKET_GROUP=iris-services`；
- `iris-khala.service`：`IRIS_KHALA__SOCKET_DIR=/run/iris/sockets`、`IRIS_KHALA__SOCKET_MODE=0660`、`IRIS_KHALA__SOCKET_GROUP=iris-services`，
  节点套接字用 `IRIS_KHALA__NODE_SOCKET_DIR=/run/iris/sockets/khala-nodes`、`IRIS_KHALA__NODE_SOCKET_GROUP=iris-services`、
  `IRIS_KHALA__NODE_SOCKET_DIR_MODE=0750`。

同一个共享目录也是本机 A2A 的入口：`infer` 的 UDS 在 `/run/iris/sockets/infer.sock`，
`khala` 的 `IRIS_KHALA__A2A__SOCKET` 与 `irish` 的默认 socket 都指向它，所以跨 UID 的
A2A 不需要 token；`infer` 按连接方 uid 认证（`uids` 由 `20-local-client.conf` 补，见 §4.1）。

`boxes` 的租户授权由 provision 写 drop-in
（`/etc/systemd/user/iris-boxes.service.d/10-tenants.conf`）：租户 id = 主用户名，
`IRIS_BOXES__TENANTS` 的 `uids` 包含主用户与 `iris-infer` 的 uid（每次从系统解析，
不写死数字）。否则系统服务 `iris-infer` 连用户 `iris` 的 boxes 会被 `SO_PEERCRED`
校验拒掉。

注意：

- `/run` 下的目录在重启后由 `tmpfiles.d` 重建，不要手工持久化修改权限。
- `ProtectHome=yes` 也隐藏 `/run/user`，所以把用户服务 socket 放 `$XDG_RUNTIME_DIR` 下对 infer 无效，必须放 `/run/iris/sockets`。
- 把 MCP 交给 infer：infer 是纯推理服务，智能体配置里不挂固定 MCP，也不在启动
  时连任何 MCP；工具由调用者在 A2A 请求 metadata 的 `iris.mcp`（`McpConfig`
  JSON 数组）里按请求提供。irisOS 只有一张默认卡片（id `iris`），运行环境由 `irish`
  每轮请求按引导符提供：`:` 给 `boxes` 沙盒 MCP（`boxes mcp --tenant iris`），`::`
  给 `irish` 自己的当前 shell MCP。
  `iris-infer.service` 的 `IRIS_INFER__MCP_COMMANDS` 白名单限定能启动哪些 MCP
  命令（默认只允许 `/usr/bin/boxes` 与 `/usr/bin/irish`）。
- **启动顺序**：infer 启动时不连任何 MCP（连不上某个 MCP 只在该请求上报错），
  不再需要等用户服务的套接字。
  - `provision.sh` 仍写 drop-in `/etc/systemd/system/iris-infer.service.d/10-user-
    manager.conf`，内容是 `After=user@<uid>.service` 与 `Wants=user@<uid>.service`
    （uid 从系统解析）；同目录的 `20-local-client.conf` 写 `IRIS_INFER__CLIENTS` 的
    uid 白名单（§4.1）。

## 5. 改配置

部署配置的唯一来源是 `irisos.toml`（字段全集示例见 `irisos.example.toml`）。没有启动参数，也不从 `/proc/cmdline` 读取配置。

- **改配置**：编辑 `irisos.toml`，然后重跑：

  ```sh
  sudo /usr/libexec/irisos/provision.sh --config-file /path/to/irisos.toml
  ```

  脚本会重新安装无密钥副本、渲染 `10-config.conf` 与 `60-iris-irish.sh`，并重载/重启服务。要永久固化在镜像里，重新用 `.agents/skills/irisos-build` 构建镜像。
- **uid 授权**：在 `irisos.toml` 的 `[[infer.clients]].uids` 与 `[boxes.tenants.<名>].uids` 里写数字或符号 uid，重跑 provision 即可；不要手改 `10-config.conf`（下次 provision 会覆盖）。
- **`irish` 没有单元**：其配置由 `[irish]` 渲染到 `/etc/profile.d/60-iris-irish.sh`；新登录 shell 生效，或手动 `source` 该文件。
- **不要**把密钥写进单元或生成的 drop-in（见 §6）；`irisos.toml` 里的 `provider.api_key` 只在本地测试 VM 脚本和 provision 加密凭证时使用。
- 变量表见 [`docs/design/config.md`](../docs/design/config.md)。
## 6. 密钥注入与轮换

原则：provider API key 只给 `iris-infer.service`；不进镜像、不进 `Environment=`、不进日志。
这是现在唯一的 token：本机客户端之间的 A2A 走 UDS 按 uid 认证（见 §4.1），既不生成也不落盘。

密文位置：`/var/lib/iris/credstore/iris-infer-api-key`（`root:root`，`0600`；目录 `0700`）。放 `/var` 是因为 `bootc rollback` 不回滚 `/var`。

### 6.1 通过 provisioning（推荐）

```sh
sudo /usr/libexec/irisos/provision.sh
# 交互提示输入 key（不回显），或：
sudo /usr/libexec/irisos/provision.sh --api-key-file /path/to/keyfile
```

轮换密钥：再次提供 `--api-key-file` 即可（脚本原子替换密文并重启 `iris-infer.service`）：

```sh
sudo /usr/libexec/irisos/provision.sh --api-key-file /path/to/new-key
```

### 6.2 手动命令

以下命令中 `$KEY` 不要写进 shell 历史；推荐用 `read -rsp` 或管道直接传给 `systemd-creds`：

```sh
sudo install -d -m 0700 -o root -g root /var/lib/iris/credstore
read -rsp 'provider API key: ' API_KEY; echo
printf '%s' "$API_KEY" | sudo systemd-creds encrypt \
  --name=iris-infer-api-key - /var/lib/iris/credstore/iris-infer-api-key.tmp
unset API_KEY
sudo chown root:root /var/lib/iris/credstore/iris-infer-api-key.tmp
sudo chmod 0600 /var/lib/iris/credstore/iris-infer-api-key.tmp
sudo mv -f /var/lib/iris/credstore/iris-infer-api-key.tmp /var/lib/iris/credstore/iris-infer-api-key
sudo systemctl restart iris-infer.service
```

说明：

- `systemd-creds encrypt` 默认 `--with-key=auto`：有 TPM2 且 `/var/lib/systemd` 在持久介质时同时绑定 TPM2 与 host key；无 TPM2 但有持久 `/var` 时使用 `/var/lib/systemd/credential.secret` 的 host key；两者都不可用（例如某些容器/临时 root 环境）会失败。重装系统或更换硬件后需要重新注入密钥。
- `iris-infer.service` 通过 `LoadCredentialEncrypted=` 把密文解密为 `$CREDENTIALS_DIRECTORY/iris-infer-api-key`，并设 `Environment=IRIS_API_KEY_FILE=%d/iris-infer-api-key`。应用应读取 `IRIS_API_KEY_FILE` 或 `$CREDENTIALS_DIRECTORY/iris-infer-api-key`。
- 密钥不走配置：`Provider::api_key` 的查找顺序是 `api_key_file` → `IRIS_API_KEY_FILE` → `$CREDENTIALS_DIRECTORY/iris-infer-api-key` → `api_key_env` 指名的环境变量（保留给本地开发）。
- 当前只有一个 credential `iris-infer-api-key`（客户端已经没有任何 token 或凭证；本机 A2A 走 UDS 按 uid 认证，见 §4.1）。多个命名 provider 各自需要独立密钥的部署方案尚未实现（需要与 infer worker 对齐 credential 名称与配置字段）。
- 不要把密钥放到 `SetCredential=`、`Environment=` 或镜像层。

## 7. 升级与回滚

- `bootc upgrade` 默认下载并 staged，在关机时由 `ostree-finalize-staged.service` 应用；`--apply` 立即重启应用，`--download-only` 只下载，`--from-downloaded` 解锁已下载更新，`--check` 只查元数据。升级会原子更新 `/usr` 中的二进制与单元。
- `bootc rollback` 切回上一个部署；有 staged 更新会被丢弃；`bootc switch` 换镜像来源，保留 `/etc`、`/var`。
- **`/var` 不回滚**：`/var/lib/iris/credstore`（密钥密文）、`/var/lib/iris-infer`、`/home`（通常指向 `/var/home`）和 linger 状态保留。
- **`/etc` 风险**：rollback 可能让 `/etc`（包括 `/etc/shells` 的新增项、`/etc/passwd` 里的用户改动、`/etc/systemd/system/iris-infer.service.d/` 与 `/etc/systemd/user/iris-boxes.service.d/` 两个 drop-in 目录）回到旧部署状态；升级后也受 `/etc` 3-way merge 影响。升级或回滚后请重新运行 `sudo /usr/libexec/irisos/provision.sh`（幂等）并核对用户 shell、`/etc/shells`、linger、用户服务、drop-in 与凭证。
- 自动更新策略（是否启用 `bootc-fetch-apply-updates.timer`）尚未拍板，本目录不代为启用。

## 8. 验收检查清单

### 构建期（2026-12-15 已在容器里执行 `podman build` 与 `bootc container lint`，未在 bootc 主机上验证）

- `podman build -f irisos/Containerfile -t localhost/irisos:dev irisos/` 成功；其中最后的 `bootc container lint` 输出 11 通过 / 3 警告。
- 镜像内检查：`/usr/bin/{irish,khala,infer,skill,boxes}` 存在且可执行；`/etc/shells` 含 `/usr/bin/irish`；`iris-infer.service` 已 enable；`/usr/lib/sysusers.d/iris.conf`、`/usr/lib/tmpfiles.d/iris.conf` 存在；镜像内没有任何密钥文件，也不应有预先烘焙的 `/etc/ssh/ssh_host_*`（主机密钥应由运行时生成，若构建环境意外生成需删除）。
- `bootc container lint` 单独再次执行应通过。

### 运行期

| 检查项 | 命令 | 期望 |
| --- | --- | --- |
| bootc 状态 | `bootc status`（或 `bootc status --format=json`） | 当前部署与镜像来源正常；升级/回滚后可看到对应部署 |
| 主用户与 shell | `getent passwd iris iris-admin root` | `iris` 与 `root` 的 shell 均为 `/usr/bin/irish`；`iris-admin` 为 `/bin/bash` |
| 合法 shell | `grep -x /usr/bin/irish /etc/shells` | 输出 `/usr/bin/irish` |
| SELinux 标签 | `ls -lZ /usr/bin/irish /etc/shells /usr/lib/systemd/system/iris-infer.service` | `/usr/bin/irish` 为可执行文件标签（如 `bin_t`）；未被错误标成 `default_t` |
| linger | `loginctl show-user iris -p Linger` | `Linger=yes` |
| infer 服务 | `systemctl status iris-infer.service --no-pager`、`systemctl is-enabled iris-infer.service` | enabled 且 active（密钥与模型配置就绪后；libvirt VM 验证里为 active） |
| infer 日志 | `journalctl -u iris-infer.service -b --no-pager` | 无启动失败；密钥不被打印 |
| 凭证权限 | `ls -ld /var/lib/iris /var/lib/iris/credstore; ls -l /var/lib/iris/credstore/iris-infer-api-key` | 目录 0755/0700 root:root；密文 0600 root:root；credstore 下只有 `iris-infer-api-key`，没有客户端 token 密文 |
| 用户服务 | `runuser -u iris -- env XDG_RUNTIME_DIR=/run/user/$(id -u iris) systemctl --user status podman.socket iris-skill.service iris-khala.service iris-boxes.service --no-pager` | `podman.socket` 与三个用户服务均 active（libvirt VM 验证里均 active） |
| 跨 UID 通道 | `ls -ld /run/iris/sockets; ls -l /run/iris/sockets; getent group iris-services; id iris-infer` | `/run/iris/sockets` 存在且属组 `iris-services`；`infer.sock`/`boxes.sock`/`skill.sock`/`khala.sock` 都在、权限 0660 属组 `iris-services`；`iris` 与 `iris-infer` 都在该组 |
| 本机 A2A（无需 token） | `runuser -u iris -- irish -p '你好'`（默认走 `:` 沙盒智能体；本机用 `irish -p --local '你好'`）、`ls -l /run/iris/sockets/infer.sock` | 不用任何 token 就返回模型回答；`infer.sock` 为 `srw-rw----` |
| 用户日志 | `runuser -u iris -- env XDG_RUNTIME_DIR=/run/user/$(id -u iris) journalctl --user -u iris-khala.service -b --no-pager` | 无启动失败 |
| rootless Podman | `runuser -u iris -- env XDG_RUNTIME_DIR=/run/user/$(id -u iris) podman info` | `rootless=true`、cgroup v2 正常；`/etc/subuid`、`/etc/subgid` 含 `iris` |
| SSH 非交互 | `ssh iris@<主机> true`、`ssh iris@<主机> 'printf ok'` | 均成功且输出 `ok`；退出码正确（例如 `ssh iris@<主机> 'exit 7'; echo $?` 输出 `7`） |
| SSH 交互 | `ssh -t iris@<主机>` | 进入 irish；普通命令作为 shell 命令直接执行，行首 `:` 进沙盒智能体、`::` 进本机智能体 |
| scp/sftp | `scp <本地文件> iris@<主机>:~/ && ssh iris@<主机> 'ls ~'`、`sftp iris@<主机>` | 文件传输正常，sftp 非交互模式可用 |
| break-glass | `ssh iris-admin@<主机>`（或控制台登录）、`sudo -i` | `iris-admin` 得到 bash；`sudo` 正常；`sudo -i` 进入 root 的登录 shell `/usr/bin/irish` |
| su/sudo | `su - iris -c 'echo $SHELL'`、`sudo -i` | 走对应账户的 passwd shell：`iris` 与 `root` 为 `/usr/bin/irish`，`iris-admin` 为 `/bin/bash` |
| 配置 | `systemctl cat iris-infer.service`、`systemctl --user cat iris-khala.service iris-skill.service iris-boxes.service`、`cat /etc/systemd/user/iris-boxes.service.d/10-tenants.conf` | 各单元里能看到自己的 `Environment=`（`IRIS_*__*`）；infer 的 `systemctl cat` 里看得到 `10-user-manager.conf` 与 `20-local-client.conf`（`CLIENTS` 带 `uids`）；用户 drop-in 里有 `IRIS_BOXES__TENANTS`；没有 `/etc/iris/*.toml` 之类配置文件 |
| 旧版文件已清 | `ls /etc/iris /etc/profile.d/iris-a2a.sh /var/lib/iris/credstore/iris-infer-client-iris` | 均不存在（重跑 provision 后）；`systemctl --user show iris-boxes.service -p Environment` 里有 `IRIS_BOXES__TENANTS` |

说明：

- 本机 A2A 已改走 UDS（`/run/iris/sockets/infer.sock`，按 `SO_PEERCRED` uid 认证，无 token），两个 uid 授权 drop-in 由 provision 落盘；旧的 `/etc/iris/*.env`、`/etc/profile.d/iris-a2a.sh` 与 `iris-infer-client-iris` 不再生成（重跑 provision 时删除）。
- 各服务已实现，且相关链路已在 Fedora Cloud 45 的 libvirt VM（非 bootc 镜像）里验证过；上表涉及 bootc 启动、SSH 交互、UDS 权限与 uid 认证、SELinux、`podman.socket` 与 boxes 沙箱的项需上机复核。`sftp`/`scp` 仍需上机实测。

## 9. 与各服务的对接约定

以下约定写在单元/脚本里；如果对应服务改变实现，需要同步修改这些文件。

### 配置契约

- 每个 crate 一个进程，只从自己的环境变量读配置：`IRIS_<CRATE>__<键>`，层级用双下划线，列表/映射用 JSON 文本。部署配置的唯一来源是仓库根 `irisos.toml`（镜像内是剥离 `api_key` 的副本 `/usr/libexec/irisos/irisos.toml`）；`provision.sh` 用 `render-config.py` 把它渲染成各服务的 `/etc/systemd/.../10-config.conf` 与 irish 的 `/etc/profile.d/60-iris-irish.sh`。没有 cmdline，crate 没有 `--config`。完整变量表见 [`docs/design/config.md`](../docs/design/config.md)。
- 单元里的 `Environment=` 只是模块默认值，`irisos.toml` 渲染的 `10-config.conf` 覆盖它；没有 `irisos.toml` 时 `provision.sh` 退回旧的内置 drop-in（`20-local-client.conf`、`10-tenants.conf`）。
- `Provider::api_key` 顺序：`IRIS_INFER__PROVIDER__API_KEY_FILE` → `IRIS_API_KEY_FILE` → `$CREDENTIALS_DIRECTORY/iris-infer-api-key` → `IRIS_INFER__PROVIDER__API_KEY_ENV` 指名的环境变量。`infer` 单元用 `Environment=IRIS_API_KEY_FILE=%d/iris-infer-api-key`。
- `core::tool::McpServer` 支持 stdio 与 streamable HTTP，没有 Unix socket 传输；`boxes`、`skill`、`khala` 都提供 stdio 代理（`boxes mcp --tenant <id>`、`skill mcp`、`khala mcp`/`khala node-mcp`）。MCP 不写在 `IRIS_INFER__AGENTS` 里：调用者按请求在 A2A metadata 的 `iris.mcp` 里给；能启动的命令由 `IRIS_INFER__MCP_COMMANDS` 白名单限定，khala 节点代理单独由 `IRIS_INFER__TASK_MCP_COMMANDS` 限制形状。

### `infer`

- CLI：`infer serve` 常驻；不生成默认配置。
- 运行身份/目录：作为系统用户 `iris-infer` 运行，可写 `/var/lib/iris-infer`（`StateDirectory=`）与 `/run/iris-infer`（`RuntimeDirectory=`）；`HOME=/var/lib/iris-infer`（来自 passwd 记录）；`ProtectHome=yes` 隐藏 `/home`、`/root`、`/run/user`（用户级 socket 必须经 `/run/iris/sockets` 跨 UID 通道）。
- 密钥读取：`IRIS_API_KEY_FILE` 或 `$CREDENTIALS_DIRECTORY/iris-infer-api-key`；单进程独占密钥。
- 配置变量：`IRIS_INFER__LISTEN`（默认 `127.0.0.1:8787`）、`SOCKET`（本机 UDS 入口，默认空）、`SOCKET_MODE`、`SOCKET_GROUP`、`PUBLIC_URL`、`DB`、`CLIENTS`（JSON：`name` 与 `uids`（本机 UDS 按 `SO_PEERCRED` uid 匹配，可以只有 `uids`、不需要 token）、`token_file`/`token_env`（只给 TCP HTTP 客户端））、`AGENTS`（JSON：`id`/`name`/`description`/`version`/`model`/`system_prompt`/`temperature`/`allow_self`/`default`，不再有 `mcp`）、`MCP_COMMANDS`（JSON，允许调用者按请求启动的 MCP 命令，默认 `boxes`、`/usr/bin/boxes`、`irish`、`/usr/bin/irish`；`iris-infer.service` 设为 `/usr/bin/boxes` 与 `/usr/bin/irish`）、`TASK_MCP_COMMANDS`（默认 `khala`、`/usr/bin/khala`，只接受 `node-mcp --socket <路径>` 形状）、`NODE_SOCKET_DIR`（节点代理套接字目录，默认空即不接受节点作用域 MCP；`iris-infer.service` 设为 `/run/iris/sockets/khala-nodes`）；模型提供方在 `IRIS_INFER__PROVIDER__*` 与 `IRIS_INFER__PROVIDERS__<NAME>__*`。至少一个 client 与一个 agent 才能启动。
- 监听与路由：loopback HTTP（`/healthz`、`/agents/<id>/.well-known/agent-card.json`、`/agents/<id>/jsonrpc`、根卡片 `/.well-known/agent-card.json`，指向 `default` 智能体）**加上** 公开的本机 UDS 入口 `IRIS_INFER__SOCKET=/run/iris/sockets/infer.sock`（0660、组 `iris-services`）；本机 A2A 都走 UDS，连接方按 `SO_PEERCRED` uid 认证为 `CLIENTS` 里的客户端，不需要 bearer token。`iris-infer.service` 里 `CLIENTS` 默认是 `[{"name":"iris"}]`，`uids` 由 provision 的 drop-in 补。
- 不设步数/回合数/深度/上下文窗口/单任务超时硬上限；自调用默认关闭（`allow_self = false`）；取消走 `CancelTask`。
- 日志写 stderr 由 journald 收集；收到 SIGTERM 优雅关闭（`TimeoutStopSec=15`）。

### `skill`

- CLI：`skill serve` 常驻、`skill mcp [--endpoint read|write|dangerous] [--socket <path>]` stdio 代理。不用 `--config`。
- 配置变量：`IRIS_SKILL__SOCKET`（默认 `~/.agents/skill.sock`）、`SOCKET_MODE`（默认 `0660`）、`SOCKET_DIR`、`SOCKET_GROUP`、`DB`、`ROOTS`（JSON）、`READ_ONLY`、`DANGEROUS` 等，见 [`docs/design/config.md`](../docs/design/config.md)。
- 套接字：默认 `~/.agents/skill.sock`；跨 UID 配 `IRIS_SKILL__SOCKET_DIR=/run/iris/sockets`、`SOCKET_MODE=0660`、`SOCKET_GROUP=iris-services`（文件名仍取 `SOCKET` 的文件名）。
- 不使用 socket activation；单元为 `Type=simple`。

### `khala`

- CLI：`khala serve`（单元里给出）、`khala mcp [--endpoint read|write] [--socket <path>]`、`khala node-mcp --socket <path>`。
- 配置变量：`IRIS_KHALA__SOCKET`、`DB_DIR`、`SOCKET_MODE`、`SOCKET_DIR`、`SOCKET_GROUP`、`NODE_SOCKET_*`、`RETRIES`，以及 `IRIS_KHALA__A2A__CARD_URL` / `A2A__SOCKET`（非空时走 UDS、不需要 bearer token）/ `BEARER_TOKEN_ENV` / `BEARER_TOKEN_FILE`。
- 存储：`IRIS_KHALA__DB_DIR` 下的 `graphs.db`、`experiences.db`、`methods.db`。
- 套接字：读端点 = `IRIS_KHALA__SOCKET`（`SOCKET_DIR` 非空时只换目录），写端点 = 读端点加 `.write`；跨 UID 配 `IRIS_KHALA__SOCKET_DIR=/run/iris/sockets` + `SOCKET_GROUP=iris-services`，节点套接字用 `IRIS_KHALA__NODE_SOCKET_DIR=/run/iris/sockets/khala-nodes`、`NODE_SOCKET_GROUP=iris-services`、`NODE_SOCKET_DIR_MODE=0750`。
- 不持 provider key：节点推理经 A2A 交 `infer`；`iris-khala.service` 把 `IRIS_KHALA__A2A__SOCKET` 指到 `/run/iris/sockets/infer.sock`（非空时走 UDS、不需要 bearer token），`IRIS_KHALA__A2A__CARD_URL=http://localhost`（根卡片地址，走 UDS 取卡片）。

### `boxes`

- CLI：`boxes serve` 常驻、`boxes mcp --tenant <id>` stdio 代理。
- 配置变量：`IRIS_BOXES__SOCKET_PATH`、`SOCKET_MODE`、`SOCKET_DIR`、`SOCKET_GROUP`、`PODMAN_SOCKET`、`IMAGE`、`SHELL__DEFAULT_TIMEOUT_SECS`、`TENANTS` 等；容器不设资源配额。`TENANTS` 是 JSON（`{"iris":{"uids":[1000,999]}}`），由 provision 写进 drop-in（`/etc/systemd/user/iris-boxes.service.d/10-tenants.conf`）。
- 套接字：默认 `~/.agents/boxes.sock`；跨 UID 配 `IRIS_BOXES__SOCKET_DIR=/run/iris/sockets`、`SOCKET_MODE=0660`、`SOCKET_GROUP=iris-services`（文件名仍取 `SOCKET_PATH` 的文件名）；`PODMAN_SOCKET` 缺省由 `XDG_RUNTIME_DIR`/uid 推导。
- 租户授权：`boxes serve` 按连接方的 `SO_PEERCRED` uid 判定能不能访问前言的租户，默认只允许运行它的 `iris` 用户；系统级 `infer`（`iris-infer` uid）能访问 `boxes mcp --tenant iris`，要把 `iris-infer` 的 uid 写进 `IRIS_BOXES__TENANTS`（列表非空时完全按列表校验，`iris` 自己要显式写上）。
- 依赖用户级 rootless `podman.socket`（`$XDG_RUNTIME_DIR/podman/podman.sock`）；`iris-boxes.service` 用 `Wants=podman.socket`、`After=podman.socket` 声明依赖（没有单独 drop-in），provisioning 另外 `systemctl --user enable --now podman.socket`。
- 需要 user namespace、`newuidmap/newgidmap` 与 subuid/subgid；不要给它加会阻断 rootless Podman 的加固（`NoNewPrivileges=yes`、严格 `ProtectSystem=` 等）。
- 沙箱镜像由运行时管理；不要在 bootc 镜像构建期执行 `podman pull/build`；预载/离线镜像策略尚未实现。

### `irish`

- 已 shell 化：外壳内核用 `brush-core` + `brush-builtins` + `brush-interactive`，不 `exec` 回退到 bash（决策明确不接受 bash 分发器）。
- 登录 shell 语义：`argv[0]` 前导 `-` 与 `-l/--login`；`-c 命令 [名字 [参数]]`（`-c` 后第一个非选项是 `$0`，其余是位置参数）；`-lc` 合写；脚本 `irish 脚本 [参数...]`；`-s` 或 stdin 非终端时从标准输入读命令；这些路径只走 shell，不解析 AI 前缀。
- 交互壳：默认命令模式；普通行直接按 shell 命令执行，行首 `:` 走沙盒智能体（带 `boxes` MCP），`::` 走本机智能体（把当前交互 shell 当 MCP 工具给模型，风险更高）；全角半角冒号通用。引导符只有这两种，没有模式切换开关。`-p/--print 问题` 调一次 AI（默认沙盒智能体即 `:` 那侧，`--local` 走 `::` 本机侧），`-h`/`-V`。
- AI 聊天通过 A2A 调 `infer`；irish 不跑模型、不持密钥、不装配工具。`IRIS_IRISH__A2A__SOCKET` 默认就是 `/run/iris/sockets/infer.sock`，所以零配置即可用、不需要任何 `/etc/profile.d` 注入；其余 `IRIS_IRISH__A2A__*`（`SANDBOX__URL`、`SANDBOX__TOKEN_ENV`、`LOCAL__URL`、`LOCAL__TOKEN_ENV`）与 `IRIS_IRISH__BOXES__*`、`IRIS_IRISH__HOST__*` 按需在登录环境里导出。
- 作为登录 shell 时不要求模型/A2A 就绪：普通命令、`ssh host true`、`scp`/`sftp` 不依赖 infer；连不上只在真正提问时报错。
- `iris` 与 `root` 的登录 shell 都是 `/usr/bin/irish`；break-glass 管理员 `iris-admin` 保留 `/bin/bash`。`/etc/shells` 同时保留 `/bin/bash`、`/bin/sh` 与 `/usr/bin/irish`。

## 10. 已知风险与未实现依赖

| 项 | 影响 | 现状/后续 |
| --- | --- | --- |
| 服务已实现，bootc 镜像未启动验证 | 在 Fedora Cloud 45 的 libvirt VM（非 bootc 镜像）里验证过 provision、四个服务 active、agent-card 与真实模型端点下的 A2A 推理；bootc 镜像本身未启动验证 | 代码已落地并有单测；配置在单元的 `Environment=` 里，`provision.sh` 只写 provider API key 密文与两处带 uid 的 drop-in |
| `irish` 登录 shell 场景未在 bootc 主机验证 | getty/sshd、scp/sftp、脚本、非 TTY 需上机实测 | 已 shell 化（brush）：普通命令直接执行，行首 `:`/`::` 走 A2A 聊天；libvirt VM 验证过 `irish -c` 与 `irish -p '你好'` |
| 凭证读取已实现 | `Provider::api_key` 按 `api_key_file` → `IRIS_API_KEY_FILE` → `$CREDENTIALS_DIRECTORY/iris-infer-api-key` → `api_key_env` 顺序找密钥 | 已实现并有单测；infer 从 `IRIS_API_KEY_FILE` / `$CREDENTIALS_DIRECTORY/iris-infer-api-key` 读密钥 |
| `khala` 已改为 A2A 交给 infer | 图存储改 SQLite 三库、节点作用域凭据进 A2A 请求 metadata；需在 `iris-khala.service` 里配 `IRIS_KHALA__A2A__SOCKET` 与 `CARD_URL`（UDS，无 token） | 已实现并有单测；libvirt VM 用真实模型端点跑过 A2A 链路；UDS 链路待上机复核 |
| `iris-infer` 系统服务与用户级 MCP 端点互通 | `ProtectHome=yes` 隐藏 `/home`、`/root`、`/run/user`，infer 读不到用户家目录与 `$XDG_RUNTIME_DIR` 下的 socket | 已建跨 UID 通道：共享组 `iris-services` + `/run/iris/sockets`（2775 setgid），各服务单元配 `SOCKET_DIR`/`SOCKET_MODE`/`SOCKET_GROUP`（见 §4.2）；infer 的本机 A2A 入口 `infer.sock` 也在同一目录；工具由调用者在请求 metadata 的 `iris.mcp` 里按请求提供（irish 每轮按引导符给 `boxes` 或当前 shell MCP），智能体配置不挂固定 MCP |
| `/etc/passwd` 与 rollback | 人类用户在 provisioning 创建于 `/etc/passwd`；rollback 可能回退 `/etc` 改动（shell、用户、`/etc/shells`、两个 drop-in 目录 `/etc/systemd/system/iris-infer.service.d/` 与 `/etc/systemd/user/iris-boxes.service.d/`） | `/var` 中的密钥和 linger 不受影响；升级/回滚后重跑 `provision.sh` 并核对。不要在镜像里创建人类用户 |
| 单元配置与升级覆盖 | bootc 升级会原子更新 `/usr` 里的单元文件，直接改过的 `Environment=` 会被新镜像的默认值覆盖 | 机器本地改配置用 `systemctl edit` / `systemctl --user edit` 写 drop-in（在 `/etc` 下，不受 `/usr` 更新覆盖）；升级后核对 `systemctl cat` |
| 二进制 glibc/架构不匹配 | nix devShell 产物在 Fedora bootc 45 上可能无法启动 | `Containerfile` 安装 `patchelf`，按构建容器架构（x86_64 或 aarch64）把五个二进制的解释器与 RPATH 改回系统路径，其他架构构建报错；2026-12-16 在 Fedora 45 容器里验证 x86_64 可运行；aarch64 与 bootc 主机未验证 |
| systemd credentials 与硬件/重装 | 默认 TPM2+host key 绑定；重装/换机后密文无法解密，需要重新注入；没有自动轮换/密钥服务 | 文档给出注入/轮换流程；无 TPM2 时退化为 `/var/lib/systemd/credential.secret`（root-only）；多 provider 多密钥未实现 |
| `/usr/bin/skill` 名称冲突 | 覆盖 procps-ng 的 `skill(1)` 信号工具；依赖该工具的用户脚本会行为变化 | 按决策二进制名保持 `skill`；README 与 Containerfile 已注明 |
| SELinux | 自定义目录/文件可能标签不对；provision 写的两个 drop-in（`/etc/systemd/...`）、`/var/lib/iris/credstore` 下的密文与 `/run/iris/sockets` 下的套接字标签可能需 `restorecon` | 二进制放 `/usr/bin`，不在构建期 `chcon`；上机验证 `ls -Z` 与 enforcing 模式 |
| rootless Podman 环境 | 缺 subuid/subgid、cgroup v2、用户 namespace 或 `podman.socket` 时 boxes 失败 | `provision.sh` 检查/补齐 subuid/subgid、启动 `user@<uid>.service` 并启用 `podman.socket`；上机用 `podman info` 验证；沙箱镜像未预载 |
| SSH 初始访问 | 镜像不包含密码/SSH 密钥；root 账户初始无可用凭证 | 通过控制台或安装器注入 root 公钥；provisioning 用 `--ssh-key-file` 或 `passwd`；`sshd` 已在镜像中 enable，主机密钥运行时生成 |
| 自动更新策略 | 是否启用 `bootc-fetch-apply-updates.timer` 未定；自动更新可能影响手动 rollback | 本目录不启用自动更新 timer；由运维决定 |
| 多用户/多租户 | 当前按单主用户 `iris` appliance 设计；`infer` 监听的 loopback HTTP 对本地所有用户可见 | 本机 UDS 入口按 `SO_PEERCRED` uid 认证（`IRIS_INFER__CLIENTS` 的 `uids`），权限靠共享组 `iris-services` 的 0660；loopback HTTP 仍对本地所有用户可见（要 token 就给 `CLIENTS` 加带 `token_file`/`token_env` 的客户端）；多用户隔离/TLS 未做，研究待确认问题 1、5 |
| `/var` 中的凭证与升级 | `/var` 不随镜像更新，镜像里的 `/var` 内容只在首次安装生效；凭证密文不会回滚 | 密文在 `/var/lib/iris/credstore`；tmpfiles 在启动时创建目录 |

## 11. 校验与未验证项

静态校验记录（标「本次重跑」的是文档修订时重新执行过的）：

- 配置来源：仓库根 `irisos.toml`（gitignore）由 `irisos/render-config.py` 校验并渲染为 `/etc/systemd/.../10-config.conf` 与 `/etc/profile.d/60-iris-irish.sh`；镜像里烘焙的是剥离 `api_key` 的副本；没有内核启动参数。
- 单元变量对表（本次重跑）：单元与 drop-in 里的 `IRIS_*__*` 以 `docs/design/config.md` 为变量表（`IRIS_BOXES__SOCKET_MODE` / `IRIS_BOXES__SOCKET_GROUP` 在文档里写作缩写；`IRIS_API_KEY_FILE` 是密钥查找的兼容名字）；本次新增的 `IRIS_INFER__SOCKET` / `SOCKET_MODE` / `SOCKET_GROUP`、`IRIS_INFER__CLIENTS` 的 `uids`、`IRIS_KHALA__A2A__SOCKET` 与 `IRIS_IRISH__A2A__SOCKET` 同时写入 `docs/design/config.md`。
- shell（本次重跑）：`bash -n irisos/provision.sh` 通过；`shellcheck -s bash irisos/provision.sh`（经 `nix shell nixpkgs#shellcheck`）退出码 0。`provision.sh` 里两个 `Environment=` 的 heredoc 用同一份文本在 bash 里展开验证过（uid 拼接与单引号引出来如 `'IRIS_INFER__CLIENTS=[{"name":"iris","uids":[1000,998]}]'`）。
- systemd unit（本次重跑）：`systemd-analyze verify --man=no`（经 `nix shell nixpkgs#systemd`）检查四个单元，退出码 1，只有 `ExecStart` 的 `/usr/bin/{infer,khala,boxes}` 在宿主上不存在的预期错误；带 `10-user-manager.conf` / `20-local-client.conf` / `10-tenants.conf` 副本重跑同样只有这三条，drop-in 语法与环境赋值无告警。单元与 drop-in 里的 JSON（`IRIS_INFER__CLIENTS`、`IRIS_INFER__AGENTS`）用 python `json.loads` 解过。
- sysusers（本次重跑）：在临时 root 中用 `systemd-sysusers --root=<temp>` 应用 `irisos/sysusers/iris.conf`，退出码 0，创建 `iris-services` 组（验证环境 GID 999）与 `iris-infer` 用户/组（UID/GID 998，home `/var/lib/iris-infer`，`iris-services` 成员包含 `iris-infer`）。
- tmpfiles：之前记录过 `irisos/tmpfiles/iris.conf` 能被 `systemd-tmpfiles` 解析并创建 `/var/lib/iris`（0755）与 `/var/lib/iris/credstore`（0700）；后来新增的 `/run/iris/sockets` 行本次环境没有 `systemd-tmpfiles`，未复核。本次把它改成 2775 setgid（root:iris-services，`d /run/iris/sockets 2775 root iris-services -`），与 `provision.sh` 对齐：套接字由 `iris` / `iris-infer` 在该目录里自己创建，0755 时绑不上，setgid 让 `irish` 在本机 socket 上创建的套接字属组为 `iris-services`。仍待上机用 `ls -ld /run/iris/sockets` 复核。
- Containerfile：人工核对指令序列、COPY 源路径、enable 与 lint 顺序；没有用容器构建器解析或执行。本次删掉了 `config/irisos.toml` 与 `kargs/10-iris.toml` 的 COPY/安装，剩下的 COPY 源（`dist/*`、`render-config.py`、`dist/irisos.toml`、四个单元、`sysusers/iris.conf`、`tmpfiles/iris.conf`、`provision.sh`）都由构建 skill 或仓库提供（`dist/irisos.toml` 需先运行 skill 生成）。没有新增 YAML 文件。

明确未验证（不能声称已验证）：

- 没有在 **bootc 镜像**上启动验证：构建与 lint 已在容器里做过，VM 验证用的是 Fedora Cloud 45 + cloud-init，不是 bootc 镜像；`provision.sh`、四个服务启动、agent-card 与真实模型端点下的 A2A 推理是在该 VM 里验证的。
- 没有执行 `bootc install`、`bootc upgrade`、`bootc rollback`、`bootc loader-entries`。
- 没有验证 `systemd-creds` 在真实 TPM2/host key 上的行为、`StateDirectory`/`RuntimeDirectory` 创建、`systemd-sysusers`/`tmpfiles` 在 bootc 主机上的实际行为（静态与临时 root 验证见上）。
- 没有验证 rootless Podman 的 boxes 沙箱、SELinux、SSH 交互/scp/sftp，以及 `khala`/`irish` 与本机 UDS 链路的运行期权限组合。
- 没有在 bootc 主机的 glibc 与 aarch64 上验证 `irisos/dist/` 的二进制（只在 Fedora 45 x86_64 容器里验证过 patchelf 后能跑）。

## 12. 参考

- 决策记录：`docs/research/overview.md`
- irisOS 调研与风险：`docs/research/irisos.md`
- 其他相关调研：`docs/research/infer-a2a.md`、`docs/research/irish.md`、`docs/research/skill.md`、`docs/research/toolbox.md`、`docs/research/khala.md`
- bootc 文档：<https://bootc.dev/bootc/building/bootc-users-and-groups.7.html>、<https://bootc.dev/bootc/building/bootc-building-images.7.html>、<https://bootc.dev/bootc/bootc-filesystem.7.html>
- systemd：`systemd.exec(5)`、`systemd-creds(1)`、`sysusers.d(5)`、`tmpfiles.d(5)`、`systemd.unit(5)`
