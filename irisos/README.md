# irisOS 部署与镜像打包

本目录存放 irisOS 的部署文件：Fedora bootc 45 基础镜像的 `Containerfile`、systemd 系统/用户单元、sysusers/tmpfiles 与首次启动 provisioning 脚本。

irisOS 用 systemd 把各进程编排在一起：每个 crate 一个进程、一个单元；**配置就写在单元里**（`Environment=` / `EnvironmentFile=`），各进程只从环境变量读配置，不读配置文件。完整变量表见 [`docs/design/config.md`](../docs/design/config.md)。

依据：`docs/research/overview.md` 的 2026-12-15 决策记录与 `docs/research/irisos.md` 的详细草案/风险。

当前状态（重要）：

- 这些部署文件本身已准备并做了静态校验（见「校验与未验证项」），但**没有实际构建过 bootc 镜像，也没有在 bootc 主机上运行验证过**。
- 工作区已实现 `core`、`infer`、`skill`、`boxes`、`khala` 与 shell 化的 `irish`（brush）。
- 2026-12-15 验证：`podman build -f irisos/Containerfile -t localhost/irisos:dev irisos/`
  成功（`bootc container lint` 11 通过 / 3 警告）。`bootc-image-builder` 在当前
  toolbx 里跑不了（需 rootful podman，而 rootful podman 需要 session D-Bus），
  所以改用 Fedora Cloud 45 镜像在 libvirt（`qemu:///session`，user 网络）起 VM，
  cloud-init 拉取二进制与配置、跑 `provision.sh`：provision 返回 0，
  `iris-infer` 与 `iris-skill`/`iris-khala`/`iris-boxes` 四个服务 active，
  `/agents/sandbox/.well-known/agent-card.json` 返回正常，`iris` 的登录 shell 是
  `/usr/bin/irish` 且 `irish -c` 可用。bootc 镜像本身的启动未验证。
- 2026-12-16 再验证：用本地 mock 模型端点（OpenAI 兼容 + SSE）跑通真实推理链路——
  JSON-RPC `SendMessage` 与 `irish -p "! 你好"` 都返回了模型回答。跨 UID 通道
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
| `irisos/tmpfiles/iris.conf` | `/usr/lib/tmpfiles.d/iris.conf` | `/var/lib/iris`、`/var/lib/iris/credstore` 与跨 UID 共享目录 `/run/iris/sockets` |
| `irisos/provision.sh` | `/usr/libexec/irisos/provision.sh` | 首次启动 provisioning（不自动执行，手动以 root 运行） |

## 2. 关键设计决定

- **基础镜像**：Fedora bootc 45（`quay.io/fedora/fedora-bootc:45`）。正式构建必须固定 digest；`Containerfile` 里的 tag 只是可替换占位（可用 `--build-arg BASE_IMAGE=...` 覆盖）。
- **服务形态**：二进制直接放 `/usr/bin`，随 OS 镜像原子升级/回滚，不在构建期嵌套 `podman pull/build`。`infer` 是系统服务；`skill`、`khala`、`boxes` 是主用户 `iris` 的 `systemd --user` 服务（配合 linger）；`irish` 不是常驻服务，而是登录 shell。
- **配置只在环境变量里**：每个 crate 一个进程，各进程只读自己的环境变量（`IRIS_<CRATE>__<键>`，层级用 `__`，列表/映射用 JSON 文本）；不读配置文件、不读内核命令行、没有 `--config`、不生成默认配置。irisOS 里配置就是 systemd 单元里的 `Environment=`（拼数字 uid 之类的东西用 `EnvironmentFile=`）；`irish` 是登录 shell、没有单元，它的 A2A 接线由 `/etc/profile.d/iris-a2a.sh` 导出。改配置 = 改单元或用 `systemctl edit` 加 drop-in，再重启那个服务。完整变量表见 [`docs/design/config.md`](../docs/design/config.md)。
- **密钥隔离**：只有 `iris-infer.service` 持有上游 provider API key，通过 systemd encrypted credential 注入：`LoadCredentialEncrypted=iris-infer-api-key:/var/lib/iris/credstore/iris-infer-api-key`，并设 `Environment=IRIS_API_KEY_FILE=%d/iris-infer-api-key`。密文放 `/var/lib/iris/credstore/`（0600 root:root；`/var` 不随 rollback 回滚）。`irish`、`khala`、`skill`、`boxes` 都不持有 provider key。
- **默认 shell**：`iris` 用户的登录 shell 是 `/usr/bin/irish`，且 `/etc/shells` 包含它；root 与 break-glass 管理员 `iris-admin` 保留 `/bin/bash`。按决策，`irish` 必须自身 shell 化并兼容登录 shell，**不使用 bash 分发包装器**。
- **人类用户不进镜像**：`iris` 与 `iris-admin` 由首次启动 `provision.sh` 创建（避免 `/etc/passwd` 合并/UID 漂移）；系统用户 `iris-infer` 用 `sysusers.d`（静态系统用户，便于稳定 UID 与 `/var/lib/iris-infer` 持久状态，未用 `DynamicUser=`）；`iris-infer.service` 的 `StateDirectory=/var/lib/iris-infer`、`RuntimeDirectory=/run/iris-infer` 由 systemd 管理。
- **bootc 约定**：镜像构建期只 `systemctl enable iris-infer.service`（以及 `sshd.service`），不 `start`；用户单元在 provisioning 中启用；最后执行 `bootc container lint`；不在构建期 `chcon`（SELinux 标签由 bootc 按策略生成）。不设 `iris-kargs.service` oneshot 服务，也不再用内核启动参数传配置（配置只在单元的 `Environment=` 里）。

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

**glibc/架构风险**：nix devShell 产出的动态链接二进制使用 nix 的 glibc/动态库，可能无法在 Fedora bootc 45 上运行。`Containerfile` 现在安装 `patchelf` 并把五个二进制的解释器与 RPATH 改回 `/lib64:/usr/lib64`（2026-12-16 在 Fedora 45 容器里验证可运行）。

### 3.2 固定 base digest 并构建

```sh
skopeo inspect docker://quay.io/fedora/fedora-bootc:45 | jq -r .Digest
# 把上面的 digest 代入，下面只是示例：
#   quay.io/fedora/fedora-bootc@sha256:<digest>

podman build -f irisos/Containerfile -t irisos:dev irisos/
# 或：
podman build -f irisos/Containerfile \
  --build-arg BASE_IMAGE=quay.io/fedora/fedora-bootc@sha256:<digest> \
  -t irisos:dev irisos/
```

`Containerfile` 最后会运行 `bootc container lint`。本 README 的编写环境没有实际构建该镜像（见「校验与未验证项」）。

### 3.3 安装

用 `bootc install`（`to-filesystem` / `to-disk` 等子命令，具体参数以目标机上 `bootc install --help` 为准）或 `bootc-image-builder` 安装镜像。不要在 `Containerfile` 构建期嵌套 Podman 拉取/构建镜像。

首次启动后，通过控制台或安装器注入的 root SSH 公钥登录 root（root shell 保持 bash；镜像没有内置密码或 SSH 密钥），运行首次启动 provisioning：

```sh
sudo /usr/libexec/irisos/provision.sh
```

也可以在仓库里直接运行 `sudo ./irisos/provision.sh`；脚本幂等，可重复执行。

## 4. 首次启动 provisioning

`provision.sh` 以 root 在已启动的 irisOS 上运行，执行：

1. 确保 `/etc/shells` 包含 `/usr/bin/irish`。
2. 应用 `systemd-sysusers`，确认系统用户 `iris-infer` 与共享组 `iris-services`（把 `iris-infer` 与主用户 `iris` 加入该组），创建共享套接字目录 `/run/iris/sockets`（root:iris-services，见 §4.2），并创建/修正 `/var/lib/iris`（0755 root:root）与 `/var/lib/iris/credstore`（0700 root:root）。
3. 创建/修正主用户 `iris`（`useradd -m -s /usr/bin/irish iris`；已存在则确保 shell 为 `/usr/bin/irish`），并确保 `/etc/subuid`、`/etc/subgid` 有 rootless Podman 需要的范围（Fedora 的 `useradd` 默认自动分配；脚本会检查并在缺失时用 `usermod --add-subuids/--add-subgids` 兜底）。
4. 创建/修正 break-glass 管理员 `iris-admin`（shell `/bin/bash`，加入 `wheel` 组）；root 的 shell 不修改，只检查并提示。
5. 可选安装 SSH 公钥（`--ssh-key-file`）。
6. A2A 接线与 boxes 租户授权：生成客户端 token、写 infer 的客户端凭证、写 `/etc/iris/a2a.env`、`/etc/profile.d/iris-a2a.sh` 与 `/etc/iris/boxes.env`（`IRIS_BOXES__TENANTS`，uid 从系统解析），详见 §4.1。配置本身在单元里，provision 不分发配置。
7. 开启 `loginctl enable-linger iris`，启动 `user@<uid>.service`，然后以 `iris` 用户执行 `systemctl --user`：启用 `podman.socket`、`iris-skill.service`、`iris-khala.service`、`iris-boxes.service` 并立即启动。
8. 注入 API key：如果 `--api-key-file` 未提供且 credstore 已有密文则保留并重启 `iris-infer.service`；否则在交互终端提示输入（不回显）或提示手动命令；成功写入后 `chmod 0600` 并重启 `iris-infer.service`。
9. 最后打印验收命令。

注意：首次启动时如果还没有注入凭证，`iris-infer.service` 会因 `LoadCredentialEncrypted` 找不到密文而启动失败（systemd 会按启动限制重试后停止）；`setup_a2a` 与密钥注入写好两份密文并 `systemctl restart` 后再正常启动。

选项：

| 选项 | 作用 |
| --- | --- |
| `--api-key-file <path>` | 从文件读取 provider API key（去行尾 CR/LF），用 `systemd-creds encrypt --name=iris-infer-api-key - ...` 加密写入 `/var/lib/iris/credstore/iris-infer-api-key`，并重启 `iris-infer.service`。再次提供即轮换。 |
| `--ssh-key-file <path>` | 把 OpenSSH 公钥（可多行）幂等写入 `iris` 与 `iris-admin` 的 `~/.ssh/authorized_keys`（0600，`restorecon` 如可用）。 |
| `-h`, `--help` | 显示帮助。 |

环境变量可覆盖 `PRIMARY_USER`（默认 `iris`）、`BREAKGLASS_USER`（默认 `iris-admin`）、`IRIS_SUBID_START`（默认 `524288`）、`IRIS_SUBID_COUNT`（默认 `65536`）。

脚本不设置任何用户密码；登录前请用 `passwd iris` / `passwd iris-admin` 设置密码，或用 `--ssh-key-file` 安装公钥。不要用 `bash -x` 运行脚本，避免泄露密钥。

### 4.1 A2A 接线与 boxes 租户授权（provision.sh 的 `setup_a2a`）

`infer` 与客户端（`irish`、`khala`）之间的 bearer token 由 provisioning 生成；**配置**不在这里——配置写在 systemd 单元的 `Environment=` 里（见 [`docs/design/config.md`](../docs/design/config.md)）。

| 位置 | 内容 | 谁读 |
| --- | --- | --- |
| `/etc/iris/a2a-token`（root:iris 0640） | 随机客户端 token，首次生成、以后复用 | 人看/手工 curl |
| `/var/lib/iris/credstore/iris-infer-client-iris` | 同一 token 的 systemd-creds 密文 | `iris-infer.service`（`LoadCredentialEncrypted`），对应 `IRIS_INFER__CLIENTS` 里 `token_file = "iris-infer-client-iris"` |
| `/etc/iris/a2a.env`（root:iris 0640） | `IRIS_A2A_SANDBOX_TOKEN`、`IRIS_A2A_LOCAL_TOKEN`、`IRIS_KHALA_A2A_TOKEN` | `iris-khala.service`（`EnvironmentFile=`）与 `/etc/profile.d/iris-a2a.sh` |
| `/etc/profile.d/iris-a2a.sh`（0644） | 导出 `irish` 的 `IRIS_IRISH__A2A__*`（默认模式与沙盒/本机两个 infer 地址），再 `set -a; . /etc/iris/a2a.env` | `irish` 登录壳 |
| `/etc/iris/boxes.env`（root:iris 0640） | `IRIS_BOXES__TENANTS={"iris":{"uids":[<iris uid>,<iris-infer uid>]}}`（uid 每次从系统解析） | `iris-boxes.service`（`EnvironmentFile=`） |

没有 `irisos.toml`，也没有「配置分发」这一步：`/etc/iris/` 下只有 token、凭证与
两个环境文件（`a2a.env`、`boxes.env`）。
各模块的配置都在自己单元的 `Environment=` 里（例如 `iris-khala.service` 的
`IRIS_KHALA__SOCKET_DIR`、`IRIS_KHALA__A2A__CARD_URL`）。

注意：

- `infer` 智能体默认**没有挂 MCP 工具**：`infer` 启动时连不上某个 MCP 服务会直接
  失败（不静默降级），而用户级 MCP 服务（`iris` 用户）与系统级 `iris-infer` 的启动
  顺序没有保证。确认 `boxes`/`skill`/`khala` 都在跑后，在 `iris-infer.service` 里给
  `IRIS_INFER__AGENTS` 加上各自的 `mcp` 项（`boxes mcp --tenant iris`、`skill mcp`、
  `khala mcp`）；它们靠 `/run/iris/sockets` 跨 UID 通道连通（见 §4.2）。
- 镜像构建时用 `patchelf` 把 nix 产物的解释器/RPATH 改回系统路径；否则在 Fedora 上
  因 `/nix/store` 不存在而跑不起来。

### 4.2 跨 UID 通道：`/run/iris/sockets` 与 `iris-services` 组

系统级 `iris-infer`（UID `iris-infer`）要用用户级 MCP 服务（UID `iris`），需要一个两者都能通过的目录与共享组：

| 项 | 值 |
| --- | --- |
| 共享组 | `iris-services`（`irisos/sysusers/iris.conf` 创建；`provision.sh` 把 `iris` 与 `iris-infer` 都加入） |
| 共享目录 | `/run/iris/sockets`（`tmpfiles.d` 与 `provision.sh` 创建为 root:iris-services） |
| 套接字权限 | 各服务单元里的 `IRIS_*__SOCKET_MODE=0660` 与 `IRIS_*__SOCKET_GROUP=iris-services`；节点套接字同理，目录权限需可穿过时 `IRIS_KHALA__NODE_SOCKET_DIR_MODE=0750` |

单元里的对应变量：

- `iris-boxes.service`：`IRIS_BOXES__SOCKET_DIR=/run/iris/sockets`、`IRIS_BOXES__SOCKET_MODE=0660`、`IRIS_BOXES__SOCKET_GROUP=iris-services`；
- `iris-skill.service`：`IRIS_SKILL__SOCKET_DIR=/run/iris/sockets`、`IRIS_SKILL__SOCKET_MODE=0660`、`IRIS_SKILL__SOCKET_GROUP=iris-services`；
- `iris-khala.service`：`IRIS_KHALA__SOCKET_DIR=/run/iris/sockets`、`IRIS_KHALA__SOCKET_MODE=0660`、`IRIS_KHALA__SOCKET_GROUP=iris-services`，
  节点套接字用 `IRIS_KHALA__NODE_SOCKET_DIR=/run/iris/sockets/khala-nodes`、`IRIS_KHALA__NODE_SOCKET_GROUP=iris-services`、
  `IRIS_KHALA__NODE_SOCKET_DIR_MODE=0750`。

`boxes` 的租户授权由 provision 写进 `/etc/iris/boxes.env`：租户 id = 主用户名，
`IRIS_BOXES__TENANTS` 的 `uids` 包含主用户与 `iris-infer` 的 uid（每次从系统解析，
不写死数字）。否则系统服务 `iris-infer` 连用户 `iris` 的 boxes 会被 `SO_PEERCRED`
校验拒掉。

注意：

- `/run` 下的目录在重启后由 `tmpfiles.d` 重建，不要手工持久化修改权限。
- `ProtectHome=yes` 也隐藏 `/run/user`，所以把用户服务 socket 放 `$XDG_RUNTIME_DIR` 下对 infer 无效，必须放 `/run/iris/sockets`。
- 把 MCP 挂给 infer 智能体：`iris-infer.service` 的 `IRIS_INFER__AGENTS`（JSON）里
  `sandbox` 智能体已挂了三个只读 MCP 代理（`boxes mcp --tenant iris`、`skill mcp`、
  `khala mcp`，各自带 `IRIS_*__SOCKET_DIR=/run/iris/sockets`）；要挂写端点用
  `args = ["mcp", "--endpoint", "write"]`，改完同步改同一单元里的
  `IRISOS_MCP_SOCKETS`（`ExecStartPre` 等的套接字列表）。
- **启动顺序**：infer 连不上任何一个 MCP 服务会直接启动失败（不静默降级）。
  systemd 的 system 与 user 是两套单元图，系统单元不能 `After=` 用户单元，所以：
  - `provision.sh` 写 drop-in `/etc/systemd/system/iris-infer.service.d/10-user-manager.conf`，
    内容是 `After=user@<uid>.service` 与 `Wants=user@<uid>.service`（uid 从系统解析）；
  - `iris-infer.service` 的 `ExecStartPre` 再等 `IRISOS_MCP_SOCKETS` 里三个套接字文件
    出现（Unix socket）；等不到则启动超时失败，由 `Restart=on-failure` 重试。

## 5. 改配置

配置就在 systemd 单元里（`Environment=` / `EnvironmentFile=`）。没有配置文件，也没有
启动参数（旧的 `irisos/kargs/10-iris.toml` 与 `/proc/cmdline` 读取已删除）。

- **改某个服务的配置**：编辑对应单元，或用 drop-in：
  `sudo systemctl edit iris-infer.service`、
  `systemctl --user edit iris-khala.service`（`iris-skill`、`iris-boxes` 同理），
  然后 `systemctl restart iris-infer.service` / `systemctl --user restart iris-khala.service`。
- **列表/映射类配置**（`IRIS_INFER__AGENTS`、`CLIENTS`、`IRIS_SKILL__ROOTS`、
  `IRIS_BOXES__TENANTS`）写成一行 JSON 文本，注意在单元里的引号与转义。
- **`irish` 的 A2A 接线**（`IRIS_IRISH__A2A__*`）没有单元，写在 `/etc/profile.d/iris-a2a.sh`（由 provision 生成，重新登录后生效）；`boxes` 的租户授权在 `/etc/iris/boxes.env`（uid 从系统解析，改它请重跑 `provision.sh`）。
- **不要**把密钥写进单元（见 §6）；单元里只放 `IRIS_*__API_KEY_ENV` / `TOKEN_ENV`
  这类变量名。
- 变量表见 [`docs/design/config.md`](../docs/design/config.md)。

## 6. 密钥注入与轮换

原则：provider API key 只给 `iris-infer.service`；不进镜像、不进 `Environment=`、不进日志。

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
- 当前只有一个 credential `iris-infer-api-key`；多个命名 provider 各自需要独立密钥的部署方案尚未实现（需要与 infer worker 对齐 credential 名称与配置字段）。
- 不要把密钥放到 `SetCredential=`、`Environment=` 或镜像层。

## 7. 升级与回滚

- `bootc upgrade` 默认下载并 staged，在关机时由 `ostree-finalize-staged.service` 应用；`--apply` 立即重启应用，`--download-only` 只下载，`--from-downloaded` 解锁已下载更新，`--check` 只查元数据。升级会原子更新 `/usr` 中的二进制与单元。
- `bootc rollback` 切回上一个部署；有 staged 更新会被丢弃；`bootc switch` 换镜像来源，保留 `/etc`、`/var`。
- **`/var` 不回滚**：`/var/lib/iris/credstore`（密钥密文）、`/var/lib/iris-infer`、`/home`（通常指向 `/var/home`）和 linger 状态保留。
- **`/etc` 风险**：rollback 可能让 `/etc`（包括 `/etc/shells` 的新增项、`/etc/passwd` 里的用户改动、`/etc/iris/a2a.env` 与 `/etc/iris/boxes.env`）回到旧部署状态；升级后也受 `/etc` 3-way merge 影响。升级或回滚后请重新运行 `sudo /usr/libexec/irisos/provision.sh`（幂等）并核对用户 shell、`/etc/shells`、linger、用户服务与凭证。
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
| 主用户与 shell | `getent passwd iris iris-admin root` | `iris` shell 为 `/usr/bin/irish`；`iris-admin` 与 `root` 为 `/bin/bash` |
| 合法 shell | `grep -x /usr/bin/irish /etc/shells` | 输出 `/usr/bin/irish` |
| SELinux 标签 | `ls -lZ /usr/bin/irish /etc/shells /usr/lib/systemd/system/iris-infer.service` | `/usr/bin/irish` 为可执行文件标签（如 `bin_t`）；未被错误标成 `default_t` |
| linger | `loginctl show-user iris -p Linger` | `Linger=yes` |
| infer 服务 | `systemctl status iris-infer.service --no-pager`、`systemctl is-enabled iris-infer.service` | enabled 且 active（密钥与模型配置就绪后；libvirt VM 验证里为 active） |
| infer 日志 | `journalctl -u iris-infer.service -b --no-pager` | 无启动失败；密钥不被打印 |
| 凭证权限 | `ls -ld /var/lib/iris /var/lib/iris/credstore; ls -l /var/lib/iris/credstore/iris-infer-api-key` | 目录 0755/0700 root:root；密文 0600 root:root |
| 用户服务 | `runuser -u iris -- env XDG_RUNTIME_DIR=/run/user/$(id -u iris) systemctl --user status podman.socket iris-skill.service iris-khala.service iris-boxes.service --no-pager` | `podman.socket` 与三个用户服务均 active（libvirt VM 验证里均 active） |
| 跨 UID 通道 | `ls -ld /run/iris/sockets; getent group iris-services; id iris-infer` | `/run/iris/sockets` 存在且属组 `iris-services`；`iris` 与 `iris-infer` 都在该组 |
| 用户日志 | `runuser -u iris -- env XDG_RUNTIME_DIR=/run/user/$(id -u iris) journalctl --user -u iris-khala.service -b --no-pager` | 无启动失败 |
| rootless Podman | `runuser -u iris -- env XDG_RUNTIME_DIR=/run/user/$(id -u iris) podman info` | `rootless=true`、cgroup v2 正常；`/etc/subuid`、`/etc/subgid` 含 `iris` |
| SSH 非交互 | `ssh iris@<主机> true`、`ssh iris@<主机> 'printf ok'` | 均成功且输出 `ok`；退出码正确（例如 `ssh iris@<主机> 'exit 7'; echo $?` 输出 `7`） |
| SSH 交互 | `ssh -t iris@<主机>` | 进入 irish；普通命令作为 shell 命令执行，特殊前缀进入 AI |
| scp/sftp | `scp <本地文件> iris@<主机>:~/ && ssh iris@<主机> 'ls ~'`、`sftp iris@<主机>` | 文件传输正常，sftp 非交互模式可用 |
| break-glass | `ssh iris-admin@<主机>`（或控制台登录）、`sudo -i` | 得到 bash；`sudo` 正常；root shell 为 bash |
| su/sudo | `su - iris -c 'echo $SHELL'`、`sudo -i` | 走对应的 passwd shell；root 不受影响 |
| 配置 | `systemctl cat iris-infer.service`、`systemctl --user cat iris-khala.service iris-skill.service iris-boxes.service`、`cat /etc/iris/boxes.env` | 各单元里能看到自己的 `Environment=`（`IRIS_*__*`），`boxes.env` 里有 `IRIS_BOXES__TENANTS`；没有 `/etc/iris/*.toml` 之类配置文件 |

说明：各服务已实现。`provision.sh` 与服务启动、agent-card、A2A 推理（mock 模型端点）与 `irish -c` 在 Fedora Cloud 45 的 libvirt VM 里验证过，但那不是 bootc 镜像；上表涉及 bootc 启动与 SSH 交互的项需上机复核。`sftp`/`scp`、SELinux、`podman.socket` 与 boxes 沙箱仍需上机实测。

## 9. 与各服务的对接约定

以下约定写在单元/脚本里；如果对应服务改变实现，需要同步修改这些文件。

### 配置契约

- 每个 crate 一个进程，只从自己的环境变量读配置：`IRIS_<CRATE>__<键>`，层级用双下划线，列表/映射用 JSON 文本。没有配置文件，没有 cmdline，没有 `--config`。完整变量表见 [`docs/design/config.md`](../docs/design/config.md)。
- irisOS 里配置就是单元里的 `Environment=`；`provision.sh` 只生成 token/凭证与 `boxes.env`（`IRIS_BOXES__TENANTS`）。
- `Provider::api_key` 顺序：`IRIS_INFER__PROVIDER__API_KEY_FILE` → `IRIS_API_KEY_FILE` → `$CREDENTIALS_DIRECTORY/iris-infer-api-key` → `IRIS_INFER__PROVIDER__API_KEY_ENV` 指名的环境变量。`infer` 单元用 `Environment=IRIS_API_KEY_FILE=%d/iris-infer-api-key`。
- `core::tool::McpServer` 支持 stdio 与 streamable HTTP，没有 Unix socket 传输；`boxes`、`skill`、`khala` 都提供 stdio 代理（`boxes mcp --tenant <id>`、`skill mcp`、`khala mcp`/`khala node-mcp`），直接用 stdio 条目即可。智能体的 MCP 写在 `IRIS_INFER__AGENTS` 的 `mcp` 项里。

### `infer`

- CLI：`infer serve` 常驻；不生成默认配置。
- 运行身份/目录：作为系统用户 `iris-infer` 运行，可写 `/var/lib/iris-infer`（`StateDirectory=`）与 `/run/iris-infer`（`RuntimeDirectory=`）；`HOME=/var/lib/iris-infer`（来自 passwd 记录）；`ProtectHome=yes` 隐藏 `/home`、`/root`、`/run/user`（用户级 socket 必须经 `/run/iris/sockets` 跨 UID 通道）。
- 密钥读取：`IRIS_API_KEY_FILE` 或 `$CREDENTIALS_DIRECTORY/iris-infer-api-key`；单进程独占密钥。
- 配置变量：`IRIS_INFER__LISTEN`（默认 `127.0.0.1:8787`）、`PUBLIC_URL`、`DB`、`CLIENTS`（JSON：`name` 与 `token_file`/`token_env`）、`AGENTS`（JSON：`id`/`name`/`description`/`version`/`model`/`system_prompt`/`temperature`/`allow_self`/`mcp`/`default`）、`TASK_MCP_COMMANDS`（默认 `khala`、`/usr/bin/khala`，只接受 `node-mcp --socket <路径>` 形状）、`NODE_SOCKET_DIR`（按任务 MCP 允许的节点套接字目录，默认空即不接受按任务 MCP；`iris-infer.service` 设为 `/run/iris/sockets/khala-nodes`）；模型提供方在 `IRIS_INFER__PROVIDER__*` 与 `IRIS_INFER__PROVIDERS__<NAME>__*`。至少一个 client 与一个 agent 才能启动。
- 监听与路由：loopback HTTP；`/healthz`、`/agents/<id>/.well-known/agent-card.json`、`/agents/<id>/jsonrpc`、根卡片 `/.well-known/agent-card.json`（指向 `default` 智能体）；每客户端一个 bearer token（`IRIS_INFER__CLIENTS`），`iris-infer.service` 的 `LoadCredentialEncrypted=iris-infer-client-iris` 对应 `token_file = "iris-infer-client-iris"`。
- 不设步数/回合数/深度/上下文窗口/单任务超时硬上限；自调用默认关闭（`allow_self = false`）；取消走 `CancelTask`。
- 日志写 stderr 由 journald 收集；收到 SIGTERM 优雅关闭（`TimeoutStopSec=15`）。

### `skill`

- CLI：`skill serve` 常驻、`skill mcp [--endpoint read|write|dangerous] [--socket <path>]` stdio 代理。不用 `--config`。
- 配置变量：`IRIS_SKILL__SOCKET`（默认 `~/.agents/skill.sock`）、`SOCKET_MODE`（默认 `0660`）、`SOCKET_DIR`、`SOCKET_GROUP`、`DB`、`ROOTS`（JSON）、`READ_ONLY`、`DANGEROUS` 等，见 [`docs/design/config.md`](../docs/design/config.md)。
- 套接字：默认 `~/.agents/skill.sock`；跨 UID 配 `IRIS_SKILL__SOCKET_DIR=/run/iris/sockets`、`SOCKET_MODE=0660`、`SOCKET_GROUP=iris-services`（文件名仍取 `SOCKET` 的文件名）。
- 不使用 socket activation；单元为 `Type=simple`。

### `khala`

- CLI：`khala serve`（单元里给出）、`khala mcp [--endpoint read|write] [--socket <path>]`、`khala node-mcp --socket <path>`。
- 配置变量：`IRIS_KHALA__SOCKET`、`DB_DIR`、`SOCKET_MODE`、`SOCKET_DIR`、`SOCKET_GROUP`、`NODE_SOCKET_*`、`RETRIES`，以及 `IRIS_KHALA__A2A__CARD_URL` / `BEARER_TOKEN_ENV` / `BEARER_TOKEN_FILE`。
- 存储：`IRIS_KHALA__DB_DIR` 下的 `graphs.db`、`experiences.db`、`methods.db`。
- 套接字：读端点 = `IRIS_KHALA__SOCKET`（`SOCKET_DIR` 非空时只换目录），写端点 = 读端点加 `.write`；跨 UID 配 `IRIS_KHALA__SOCKET_DIR=/run/iris/sockets` + `SOCKET_GROUP=iris-services`，节点套接字用 `IRIS_KHALA__NODE_SOCKET_DIR=/run/iris/sockets/khala-nodes`、`NODE_SOCKET_GROUP=iris-services`、`NODE_SOCKET_DIR_MODE=0750`。
- 不持 provider key：节点推理经 A2A 交 `infer`，凭据从 `/etc/iris/a2a.env` 的 `IRIS_KHALA_A2A_TOKEN` 读（`iris-khala.service` 的 `EnvironmentFile=-/etc/iris/a2a.env`）。

### `boxes`

- CLI：`boxes serve` 常驻、`boxes mcp --tenant <id>` stdio 代理。
- 配置变量：`IRIS_BOXES__SOCKET_PATH`、`SOCKET_MODE`、`SOCKET_DIR`、`SOCKET_GROUP`、`PODMAN_SOCKET`、`IMAGE`、`SHELL__DEFAULT_TIMEOUT_SECS`、`TENANTS` 等；容器不设资源配额。`TENANTS` 是 JSON（`{"iris":{"uids":[1000,999]}}`），由 provision 写进 `/etc/iris/boxes.env`。
- 套接字：默认 `~/.agents/boxes.sock`；跨 UID 配 `IRIS_BOXES__SOCKET_DIR=/run/iris/sockets`、`SOCKET_MODE=0660`、`SOCKET_GROUP=iris-services`（文件名仍取 `SOCKET_PATH` 的文件名）；`PODMAN_SOCKET` 缺省由 `XDG_RUNTIME_DIR`/uid 推导。
- 租户授权：`boxes serve` 按连接方的 `SO_PEERCRED` uid 判定能不能访问前言的租户，默认只允许运行它的 `iris` 用户；系统级 `infer`（`iris-infer` uid）能访问 `boxes mcp --tenant iris`，要把 `iris-infer` 的 uid 写进 `IRIS_BOXES__TENANTS`（列表非空时完全按列表校验，`iris` 自己要显式写上）。
- 依赖用户级 rootless `podman.socket`（`$XDG_RUNTIME_DIR/podman/podman.sock`）；`iris-boxes.service` 用 `Wants=podman.socket`、`After=podman.socket` 声明依赖（没有单独 drop-in），provisioning 另外 `systemctl --user enable --now podman.socket`。
- 需要 user namespace、`newuidmap/newgidmap` 与 subuid/subgid；不要给它加会阻断 rootless Podman 的加固（`NoNewPrivileges=yes`、严格 `ProtectSystem=` 等）。
- 沙箱镜像由运行时管理；不要在 bootc 镜像构建期执行 `podman pull/build`；预载/离线镜像策略尚未实现。

### `irish`

- 已 shell 化：外壳内核用 `brush-core` + `brush-builtins` + `brush-interactive`，不 `exec` 回退到 bash（决策明确不接受 bash 分发器）。
- 登录 shell 语义：`argv[0]` 前导 `-` 与 `-l/--login`；`-c 命令 [名字 [参数]]`（`-c` 后第一个非选项是 `$0`，其余是位置参数）；`-lc` 合写；脚本 `irish 脚本 [参数...]`；`-s` 或 stdin 非终端时从标准输入读命令；这些路径只走 shell，不解析 AI 前缀。
- 交互壳：默认命令模式；`! 问题` 走沙盒智能体，`^ 问题` 走本机智能体，`$ 命令` 强制按 shell 执行，`?` 在默认命令与默认聊天之间切换；`-p/--print 问题` 调一次 AI（`--local` 走本机），`-h`/`-V`。
- AI 聊天通过 A2A 调 `infer`；irish 不跑模型、不持密钥、不装配工具。配置读 `IRIS_IRISH__A2A__*`（`DEFAULT_MODE`、`SANDBOX__URL`、`SANDBOX__TOKEN_ENV`、`LOCAL__URL`、`LOCAL__TOKEN_ENV`）：`irish` 是登录 shell、没有 systemd 单元，这五个变量由 `/etc/profile.d/iris-a2a.sh` 导出（地址写在该脚本里，token 只写环境变量名、值在 `/etc/iris/a2a.env`）。
- 作为登录 shell 时不要求模型/A2A 就绪：普通命令、`ssh host true`、`scp`/`sftp` 不依赖 infer；连不上只在真正提问时报错。
- root 与 `iris-admin` 不把 shell 改为 irish；`/etc/shells` 同时保留 `/bin/bash`、`/bin/sh` 与 `/usr/bin/irish`。

## 10. 已知风险与未实现依赖

| 项 | 影响 | 现状/后续 |
| --- | --- | --- |
| 服务已实现，bootc 镜像未启动验证 | 在 Fedora Cloud 45 的 libvirt VM（非 bootc 镜像）里验证过 provision、四个服务 active、agent-card 与 mock 模型端点下的 A2A 推理；bootc 镜像本身未启动验证 | 代码已落地并有单测；配置在单元的 `Environment=` 里，`provision.sh` 只写 token/凭证与 `boxes.env` |
| `irish` 登录 shell 场景未在 bootc 主机验证 | getty/sshd、scp/sftp、脚本、非 TTY 需上机实测 | 已 shell 化（brush）：普通命令直接执行，`!`/`^`/`?` 走 A2A 聊天；libvirt VM 验证过 `irish -c` 与 `irish -p "! ..."` |
| 凭证读取已实现 | `Provider::api_key` 按 `api_key_file` → `IRIS_API_KEY_FILE` → `$CREDENTIALS_DIRECTORY/iris-infer-api-key` → `api_key_env` 顺序找密钥 | 已实现并有单测；infer 从 `IRIS_API_KEY_FILE` / `$CREDENTIALS_DIRECTORY/iris-infer-api-key` 读密钥 |
| `khala` 已改为 A2A 交给 infer | 图存储改 SQLite 三库、节点作用域凭据进 A2A 请求 metadata；需在 `iris-khala.service` 里配 `IRIS_KHALA__A2A__CARD_URL` 与 token | 已实现并有单测；libvirt VM 的 mock 模型端点下跑过 A2A 链路，真实模型未跑 |
| `iris-infer` 系统服务与用户级 MCP 端点互通 | `ProtectHome=yes` 隐藏 `/home`、`/root`、`/run/user`，infer 读不到用户家目录与 `$XDG_RUNTIME_DIR` 下的 socket | 已建跨 UID 通道：共享组 `iris-services` + `/run/iris/sockets`，各服务单元配 `SOCKET_DIR`/`SOCKET_MODE`/`SOCKET_GROUP`（见 §4.2）；`iris-infer.service` 的 `IRIS_INFER__AGENTS` 里尚未挂 MCP 工具 |
| `/etc/passwd` 与 rollback | 人类用户在 provisioning 创建于 `/etc/passwd`；rollback 可能回退 `/etc` 改动（shell、用户、`/etc/shells`、`/etc/iris/{a2a,boxes}.env`） | `/var` 中的密钥和 linger 不受影响；升级/回滚后重跑 `provision.sh` 并核对。不要在镜像里创建人类用户 |
| 单元配置与升级覆盖 | bootc 升级会原子更新 `/usr` 里的单元文件，直接改过的 `Environment=` 会被新镜像的默认值覆盖 | 机器本地改配置用 `systemctl edit` / `systemctl --user edit` 写 drop-in（在 `/etc` 下，不受 `/usr` 更新覆盖）；升级后核对 `systemctl cat` |
| 二进制 glibc/架构不匹配 | nix devShell 产物在 Fedora bootc 45 上可能无法启动 | `Containerfile` 安装 `patchelf` 并把五个二进制的解释器与 RPATH 改回 `/lib64:/usr/lib64`；2026-12-16 在 Fedora 45 容器里验证可运行；bootc 主机未验证 |
| systemd credentials 与硬件/重装 | 默认 TPM2+host key 绑定；重装/换机后密文无法解密，需要重新注入；没有自动轮换/密钥服务 | 文档给出注入/轮换流程；无 TPM2 时退化为 `/var/lib/systemd/credential.secret`（root-only）；多 provider 多密钥未实现 |
| `/usr/bin/skill` 名称冲突 | 覆盖 procps-ng 的 `skill(1)` 信号工具；依赖该工具的用户脚本会行为变化 | 按决策二进制名保持 `skill`；README 与 Containerfile 已注明 |
| SELinux | 自定义目录/文件可能标签不对；`/etc/iris/` 下的 `a2a.env`、`boxes.env`、token 与凭证由管理员/provision 创建，标签可能需 `restorecon` | 二进制放 `/usr/bin`，不在构建期 `chcon`；上机验证 `ls -Z` 与 enforcing 模式 |
| rootless Podman 环境 | 缺 subuid/subgid、cgroup v2、用户 namespace 或 `podman.socket` 时 boxes 失败 | `provision.sh` 检查/补齐 subuid/subgid、启动 `user@<uid>.service` 并启用 `podman.socket`；上机用 `podman info` 验证；沙箱镜像未预载 |
| SSH 初始访问 | 镜像不包含密码/SSH 密钥；root 账户初始无可用凭证 | 通过控制台或安装器注入 root 公钥；provisioning 用 `--ssh-key-file` 或 `passwd`；`sshd` 已在镜像中 enable，主机密钥运行时生成 |
| 自动更新策略 | 是否启用 `bootc-fetch-apply-updates.timer` 未定；自动更新可能影响手动 rollback | 本目录不启用自动更新 timer；由运维决定 |
| 多用户/多租户 | 当前按单主用户 `iris` appliance 设计；`infer` 监听的 loopback HTTP 对本地所有用户可见 | 客户端 bearer token 已由 `IRIS_INFER__CLIENTS` 配置；多用户隔离/TLS 未做，研究待确认问题 1、5 |
| `/var` 中的凭证与升级 | `/var` 不随镜像更新，镜像里的 `/var` 内容只在首次安装生效；凭证密文不会回滚 | 密文在 `/var/lib/iris/credstore`；tmpfiles 在启动时创建目录 |

## 11. 校验与未验证项

静态校验记录（标「本次重跑」的是文档修订时重新执行过的）：

- 配置不再是文件：`irisos/config/irisos.toml` 与 `irisos/kargs/10-iris.toml` 已删除，没有分发、没有内核启动参数；配置写在 systemd 单元的 `Environment=` 里，变量表见 [`docs/design/config.md`](../docs/design/config.md)。
- 单元变量与文档对表（本次重跑）：把四个单元与环境文件里的每个 `IRIS_*__*` 逐条对过 `docs/design/config.md`，全部有对应条目（`IRIS_BOXES__SOCKET_MODE` / `IRIS_BOXES__SOCKET_GROUP` 在文档里写作缩写 `IRIS_BOXES__SOCKET_DIR` / `__SOCKET_MODE` / `__SOCKET_GROUP`；`IRIS_API_KEY_FILE` 是密钥查找的兼容名字，文档只列 `IRIS_INFER__PROVIDER__API_KEY_FILE`）。
- shell（本次重跑）：`bash -n irisos/provision.sh` 通过；`shellcheck -s bash irisos/provision.sh`（ShellCheck 0.11.0，经 `nix shell nixpkgs#shellcheck`）退出码 0。
- systemd unit（本次重跑）：`systemd-analyze verify --man=no`（systemd 262.2，经 `nix shell nixpkgs#systemd`）直接检查四个单元，退出码 1，只有 `ExecStart` 的 `/usr/bin/{infer,khala,boxes}` 在宿主上不存在的预期错误；把 `ExecStart` 换成 `/bin/true` 的副本再跑，退出码 0、无警告。另用 `systemd-run --user` 实测：单元里单引号包住的 `Environment='IRIS_INFER__CLIENTS=[...]'` 与 `EnvironmentFile=` 里无引号的 `IRIS_BOXES__TENANTS={...}` 都原样保留引号。
- sysusers（本次重跑）：在临时 root 中用 `systemd-sysusers --root=<temp>` 应用 `irisos/sysusers/iris.conf`，退出码 0，创建 `iris-services` 组（验证环境 GID 999）与 `iris-infer` 用户/组（UID/GID 998，home `/var/lib/iris-infer`，`iris-services` 成员包含 `iris-infer`）。
- tmpfiles：之前记录过 `irisos/tmpfiles/iris.conf` 能被 `systemd-tmpfiles` 解析并创建 `/var/lib/iris`（0755）与 `/var/lib/iris/credstore`（0700）；后来新增的 `/run/iris/sockets` 行本次环境没有 `systemd-tmpfiles`，未复核。
- Containerfile：人工核对指令序列、COPY 源路径、enable 与 lint 顺序；没有用容器构建器解析或执行。本次删掉了 `config/irisos.toml` 与 `kargs/10-iris.toml` 的 COPY/安装，剩下的 COPY 源（`dist/*`、四个单元、`sysusers/iris.conf`、`tmpfiles/iris.conf`、`provision.sh`）都存在。没有新增 YAML 文件。

明确未验证（不能声称已验证）：

- 没有在 **bootc 镜像**上启动验证：构建与 lint 已在容器里做过，VM 验证用的是 Fedora Cloud 45 + cloud-init，不是 bootc 镜像。
- 没有执行 `bootc install`、`bootc upgrade`、`bootc rollback`、`bootc loader-entries`。
- 没有验证 `systemd-creds` 在真实 TPM2/host key 上的行为、`StateDirectory`/`RuntimeDirectory` 创建、`systemd-sysusers`/`tmpfiles` 在 bootc 主机上的实际行为（静态与临时 root 验证见上）。
- 没有验证 rootless Podman 的 boxes 沙箱、SELinux、SSH 交互/scp/sftp；没有跑过真实模型端点（VM 里用的是本地 mock 模型端点）。
- 没有在 bootc 主机的 glibc 上验证 `irisos/dist/` 的二进制（只在 Fedora 45 容器里验证过 patchelf 后能跑）。

## 12. 参考

- 决策记录：`docs/research/overview.md`
- irisOS 调研与风险：`docs/research/irisos.md`
- 其他相关调研：`docs/research/infer-a2a.md`、`docs/research/irish.md`、`docs/research/skill.md`、`docs/research/toolbox.md`、`docs/research/khala.md`
- bootc 文档：<https://bootc.dev/bootc/building/bootc-users-and-groups.7.html>、<https://bootc.dev/bootc/building/bootc-building-images.7.html>、<https://bootc.dev/bootc/bootc-filesystem.7.html>
- systemd：`systemd.exec(5)`、`systemd-creds(1)`、`sysusers.d(5)`、`tmpfiles.d(5)`、`systemd.unit(5)`
