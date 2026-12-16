# irisOS 部署与镜像打包

本目录存放 irisOS 的部署文件：Fedora bootc 45 基础镜像的 `Containerfile`、systemd 系统/用户单元、sysusers/tmpfiles、内核启动参数（kargs）配置、irisOS 集成配置与首次启动 provisioning 脚本。

配置按模块解耦：各模块（`infer`/`khala`/`irish`/`skill`/`boxes`）读自己的配置文件，集成由 irisOS 负责。`irisos/config/irisos.toml` 是集成配置模板，provisioning 把它复制为 `/etc/iris/irisos.toml`，再分发到各模块的 `/etc/iris/<模块>.toml`。

依据：`docs/research/overview.md` 的 2026-12-15 决策记录与 `docs/research/irisos.md` 的详细草案/风险。

当前状态（重要）：

- 这些部署文件本身已准备并做了静态校验（见「校验与未验证项」），但**没有实际构建过 bootc 镜像，也没有在 bootc 主机上运行验证过**。
- 工作区已实现 `core`、`infer`、`skill`、`boxes`、`khala` 与 shell 化的 `irish`（brush）。`irisos/config/irisos.toml` 里的 `[infer]` 段已给出可启动的客户端与智能体（至少一个 client 与一个 agent 才能启动）；`provision.sh` 的 `setup_a2a` 把 `/etc/iris/irisos.toml` 分发到 `/etc/iris/{infer,khala,irish,skill,boxes}.toml`。本目录里仍有对实现的约定，见「对其他 worker 的假设与待对齐项」。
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
| `irisos/config/irisos.toml` | `/usr/share/iris/irisos.toml` | irisOS 集成配置的镜像默认副本；provisioning 复制为 `/etc/iris/irisos.toml`，再分发到 `/etc/iris/{infer,khala,irish,skill,boxes}.toml` |
| `irisos/kargs/10-iris.toml` | `/usr/lib/bootc/kargs.d/10-iris.toml` | 启动参数非敏感模型配置示例（`irisos.*`） |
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
- **模块配置分开**：各模块读自己的配置文件，不共用一份 `config.toml`：`infer` 读 `infer.toml`（`[provider]`/`[providers.*]`/`[infer]`），`khala` 读 `khala.toml`（`[daemon]`/`[agent]`/`[khala]`），`irish` 读 `irish.toml`（`[a2a]`），`skill`/`boxes` 读 `skill.toml`/`boxes.toml`。集成在 irisOS：provisioning 从 `/etc/iris/irisos.toml` 分发到 `/etc/iris/<模块>.toml`，各单元的 `--config` 指向对应文件。
- **配置优先级**（core 配置链）：默认值 < `/etc/iris/<模块>.toml`（irisOS 分发）< 用户配置（`--config`，缺省 `~/.config/iris/<模块>.toml`）< `/proc/cmdline` 的 `irisos.*` < `IRIS_*` 环境变量（`IRIS_INFER__LISTEN`、`IRIS_KHALA__A2A__CARD_URL`、`IRIS_A2A__SANDBOX__URL`）。`[khala]` 与 irish 的 `[a2a]` 不读 cmdline。
- **模型配置走内核启动参数**：只接受 core 的 cmdline 允许列表里的键：`irisos.provider.model`、`irisos.provider.base_url`、`irisos.provider.timeout_secs`、命名 provider 如 `irisos.providers.fast.model`、`irisos.agent.temperature`、`irisos.daemon.*`、`irisos.infer.listen`/`public_url`/`db`、`irisos.storage.chats_dir`。`api_key_env` 这类名字不在允许列表里，写了会被丢弃。只放非敏感短值；**绝不放密钥**，URL 类配置拒绝 userinfo、query 与 fragment。
- **密钥隔离**：只有 `iris-infer.service` 持有上游 provider API key，通过 systemd encrypted credential 注入：`LoadCredentialEncrypted=iris-infer-api-key:/var/lib/iris/credstore/iris-infer-api-key`，并设 `Environment=IRIS_API_KEY_FILE=%d/iris-infer-api-key`。密文放 `/var/lib/iris/credstore/`（0600 root:root；`/var` 不随 rollback 回滚）。`irish`、`khala`、`skill`、`boxes` 都不持有 provider key。
- **默认 shell**：`iris` 用户的登录 shell 是 `/usr/bin/irish`，且 `/etc/shells` 包含它；root 与 break-glass 管理员 `iris-admin` 保留 `/bin/bash`。按决策，`irish` 必须自身 shell 化并兼容登录 shell，**不使用 bash 分发包装器**。
- **人类用户不进镜像**：`iris` 与 `iris-admin` 由首次启动 `provision.sh` 创建（避免 `/etc/passwd` 合并/UID 漂移）；系统用户 `iris-infer` 用 `sysusers.d`（静态系统用户，便于稳定 UID 与 `/var/lib/iris-infer` 持久状态，未用 `DynamicUser=`）；`iris-infer.service` 的 `StateDirectory=/var/lib/iris-infer`、`RuntimeDirectory=/run/iris-infer` 由 systemd 管理。
- **bootc 约定**：镜像构建期只 `systemctl enable iris-infer.service`（以及 `sshd.service`），不 `start`；用户单元在 provisioning 中启用；最后执行 `bootc container lint`；不在构建期 `chcon`（SELinux 标签由 bootc 按策略生成）。不设 `iris-kargs.service` oneshot 服务：按决策由 core 原生读取 `/proc/cmdline` 的 `irisos.*`。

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
6. A2A 接线与配置分发（`setup_a2a`）：生成客户端 token、写 infer 的客户端凭证、写 `/etc/iris/a2a.env` 与 `/etc/profile.d/iris-a2a.sh`；确保 `/etc/iris/irisos.toml` 存在（缺失时从 `/usr/share/iris/irisos.toml` 复制），再分发到 `/etc/iris/{infer,khala,irish,skill,boxes}.toml`，详见 §4.1。
7. 开启 `loginctl enable-linger iris`，启动 `user@<uid>.service`，然后以 `iris` 用户执行 `systemctl --user`：启用 `podman.socket`、`iris-skill.service`、`iris-khala.service`、`iris-boxes.service` 并立即启动。配置分发先于这一步：三个单元的 `--config` 指向 `/etc/iris/` 下的文件，文件不存在时 `skill`/`boxes` 会因写不了 `/etc` 而启动失败。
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

### 4.1 A2A 接线与配置分发（provision.sh 的 `setup_a2a`）

`infer` 与客户端（`irish`、`khala`）之间的 bearer token 和各模块的配置文件由 provisioning 自动生成：

| 位置 | 内容 | 谁读 |
| --- | --- | --- |
| `/etc/iris/a2a-token`（root:iris 0640） | 随机客户端 token，首次生成、以后复用 | 人看/手工 curl |
| `/var/lib/iris/credstore/iris-infer-client-iris` | 同一 token 的 systemd-creds 密文 | `iris-infer.service`（`LoadCredentialEncrypted`），对应 `[[infer.clients]] token_file = "iris-infer-client-iris"` |
| `/etc/iris/a2a.env`（root:iris 0640） | `IRIS_A2A_SANDBOX_TOKEN`、`IRIS_A2A_LOCAL_TOKEN`、`IRIS_KHALA_A2A_TOKEN` | `iris-khala.service`（`EnvironmentFile=`） |
| `/etc/profile.d/iris-a2a.sh`（0644） | 登录时 `set -a; . /etc/iris/a2a.env` | `irish` 登录壳（`[a2a]` 的 `token_env`） |
| `/etc/iris/irisos.toml`（0644） | irisOS 集成配置：`[provider]`、`[agent]`、`[daemon]`、`[khala]`、`[khala.a2a]`、`[skill]`、`[boxes]`、`[a2a]`、`[infer]`（含 `[[infer.clients]] iris` 与 `[[infer.agents]] sandbox/host`） | 管理员编辑；provision 从它分发 |
| `/etc/iris/{infer,khala,irish,skill,boxes}.toml`（0644） | 从 `/etc/iris/irisos.toml` 按段名分发的结果（每次重跑重新生成） | `infer`/`khala`/`irish`/`skill`/`boxes`（单元的 `--config` 指向对应文件） |

分发表（看顶层段名的第一段）：

| irisos.toml 里的段 | 分发到 |
| --- | --- |
| `[provider]`、`[providers.*]`、`[infer]`、`[storage]`、`[mcp]` | `/etc/iris/infer.toml` |
| `[agent]`、`[daemon]`、`[khala]`、`[khala.*]` | `/etc/iris/khala.toml` |
| `[a2a]`、`[a2a.*]` | `/etc/iris/irish.toml` |
| `[skill]`（及其子表） | `/etc/iris/skill.toml`（平铺格式，去掉段名） |
| `[boxes]`（及其子表） | `/etc/iris/boxes.toml`（平铺格式，去掉段名） |

不属于任何模块的段会被忽略并报警告；顶层键（不在任何 `[段]` 里）也会被忽略。

说明：

- `infer` 不用 `load_or_create`：作为系统服务运行时 HOME 是自己的状态目录，
  在那里生成默认配置会盖掉 `/etc/iris/infer.toml` 里的 `[infer]`（`khala` 也不生成默认文件，原因相同）。
- 生成的 `/etc/iris/<模块>.toml` 是分发结果，不要直接改（重跑 provision 会覆盖）；改集成配置请改 `/etc/iris/irisos.toml`。
- 生成的 `sandbox` / `host` 智能体默认**没有挂 MCP 工具**：`infer` 启动时连不上
  某个 MCP 服务会直接失败（不静默降级），而用户级 MCP 服务（`iris` 用户）与
  系统级 `iris-infer` 的启动顺序没有保证。确认 `boxes`/`skill`/`khala` 都在跑后，
  在 `[infer.agents]` 里加 `[[infer.agents.mcp]]`（`boxes mcp --tenant iris`、
  `skill mcp`、`khala mcp`）；它们靠 `/run/iris/sockets` 跨 UID 通道连通（见 §4.2）。
- 镜像构建时用 `patchelf` 把 nix 产物的解释器/RPATH 改回系统路径；否则在 Fedora 上
  因 `/nix/store` 不存在而跑不起来。

### 4.2 跨 UID 通道：`/run/iris/sockets` 与 `iris-services` 组

系统级 `iris-infer`（UID `iris-infer`）要用用户级 MCP 服务（UID `iris`），需要一个两者都能通过的目录与共享组：

| 项 | 值 |
| --- | --- |
| 共享组 | `iris-services`（`irisos/sysusers/iris.conf` 创建；`provision.sh` 把 `iris` 与 `iris-infer` 都加入） |
| 共享目录 | `/run/iris/sockets`（`tmpfiles.d` 与 `provision.sh` 创建为 root:iris-services） |
| 套接字权限 | 各服务的 `socket_mode = "0660"` 与 `socket_group = "iris-services"`；节点套接字同理，目录权限需可穿过时用 `node_socket_dir_mode = "0750"` |

服务侧配置已经在 `irisos/config/irisos.toml` 的 `[skill]`/`[boxes]`/`[khala]` 段里给出（由 provision 分发到各模块的 `/etc/iris/<模块>.toml`）：

- `boxes`（`boxes.toml`）：`socket_dir = "/run/iris/sockets"`、`socket_mode = "0660"`、`socket_group = "iris-services"`；
- `skill`（`skill.toml`）：同上；
- `khala`（`[khala]` 段）：`socket_dir = "/run/iris/sockets"`、`socket_mode = "0660"`、`socket_group = "iris-services"`，节点套接字用 `node_socket_dir = "/run/iris/sockets/khala-nodes"`、`node_socket_group = "iris-services"`、`node_socket_dir_mode = "0750"`。

`boxes` 的租户授权由 provision 自动写：租户 id = 主用户名，`[tenants.<主用户>] uids` 包含主用户与 `iris-infer` 的 uid（每次从系统解析，不写死数字）。否则系统服务 `iris-infer` 连用户 `iris` 的 boxes 会被 `SO_PEERCRED` 校验拒掉。

注意：

- `/run` 下的目录在重启后由 `tmpfiles.d` 重建，不要手工持久化修改权限。
- `ProtectHome=yes` 也隐藏 `/run/user`，所以把用户服务 socket 放 `$XDG_RUNTIME_DIR` 下对 infer 无效，必须放 `/run/iris/sockets`。
- 把 MCP 挂给 infer 智能体时，在 `/etc/iris/irisos.toml` 的 `[infer]` 里写 `[[infer.agents.mcp]]`（`command` 与 `args` 用 `boxes mcp --tenant iris`、`skill mcp`、`khala mcp` 这类 stdio 代理）；`khala` 的写端点用 `args = ["mcp", "--endpoint", "write"]`。

## 5. 覆盖 kargs 与配置

### 5.1 修改内核启动参数（kargs）

`irisos/kargs/10-iris.toml` 安装为 `/usr/lib/bootc/kargs.d/10-iris.toml`，其中是**镜像级默认值示例**（当前为 `deepseek-chat` 示例）。只允许非敏感值；值不要含空白、引号、反斜杠或换行。

- **改镜像默认值**：修改 `irisos/kargs/10-iris.toml` 后重新构建镜像。
- **安装时注入机器级参数**：`bootc install ... --karg=irisos.provider.model=<模型> --karg=irisos.provider.base_url=<URL>`（具体子命令与参数顺序以目标机 `bootc install --help` 为准）。机器级参数属于机器本地状态，会被 bootc 保留。
- **安装后修改**：
  - 新版 bootc/ostree 可用 `bootc loader-entries set-options-for-source --source iris --options "irisos.provider.model=..."`（研究文档记录需要较新的 ostree，约 2026.1+；执行前先确认本机版本，命令会 staging 新部署，重启后生效）。
  - 或按 bootc 官方文档编辑 `/boot/loader/entries`（`/boot` 通常只读挂载，需要 `unshare -m` 后 remount rw）。
  - 如果系统有 `rpm-ostree`，`rpm-ostree kargs` 也可与之互操作（但会新建部署）。

**重要限制**：

- bootc 官方文档称，本地删除镜像通过 `/usr/lib/bootc/kargs.d` 内置的参数属于 undefined behavior。不要依赖“安装后删掉镜像 kargs”。
- 如果镜像 kargs 与机器级 kargs 写了同一个键，启动参数里可能出现两个同名 token。core 的解析规则是后出现的覆盖先出现的（`parse_kernel_cmdline`），但同名 token 在 `/proc/cmdline` 里的排列由 bootloader/ostree 决定，不宜依赖。**需要按机器覆盖某个模型参数时，建议不要在同一镜像里内置同名键**：例如把 `10-iris.toml` 改成空 `kargs = []` 再构建，或统一采用机器级 kargs。
- 因为 cmdline 优先级高于 `/etc/iris/<模块>.toml`（与 `--config` 用户配置），所以镜像 kargs 里已经设置的键无法用配置文件覆盖；配置文件适合放 MCP、daemon、agent 等其余配置。

### 5.2 `/etc/iris/irisos.toml` 机器本地集成配置

镜像默认副本在 `/usr/share/iris/irisos.toml`，不要直接改（`/usr` 随镜像只读更新）。首次跑 provision 时会自动复制一份到 `/etc/iris/irisos.toml`；也可以手动准备：

```sh
sudo install -d -m 0755 /etc/iris
sudo cp -n /usr/share/iris/irisos.toml /etc/iris/irisos.toml
# 编辑 /etc/iris/irisos.toml，然后重跑 provision.sh 分发到各模块
sudo /usr/libexec/irisos/provision.sh
```

`/etc/iris/irisos.toml` 属于 `/etc` 机器本地状态，是各模块 `--config` 文件的来源（见 §4.1 的分发表）。默认内容：`[provider]` 模型名留空（由 cmdline 提供），`[infer]` 给出一套可启动的 `clients`/`agents`（至少一个 client 与一个 agent 才能启动），`[a2a]` 是 irish 的聊天接线（`!` 用 `[a2a.sandbox]`，`^` 用 `[a2a.local]`），`[skill]`/`[boxes]` 只有套接字配置，跨 UID 相关项以注释给出。

单个模块也可以放自己的用户配置（`~/.config/iris/<模块>.toml`），它的优先级高于 `/etc/iris/<模块>.toml`；`IRIS_*` 环境变量最高。

兼容性：旧的共享 `/etc/iris/config.toml`（以及 `/usr/share/iris/config.toml`）已经不再被任何模块读取，镜像也不再安装；provision 不会自动迁移它。在已升级的主机上，请把它里面仍需要的段并到 `/etc/iris/irisos.toml`，再重跑 `provision.sh`。

## 6. 密钥注入与轮换

原则：provider API key 只给 `iris-infer.service`；不进镜像、不进 `/proc/cmdline`、不进 `/etc/iris/*.toml`、不进日志。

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
- kargs 里不放 `api_key_env`：它不在 core 的 cmdline 允许列表里，写了会被丢弃；密钥不走 cmdline 与环境变量。`Provider::api_key` 的查找顺序是 `api_key_file` → `IRIS_API_KEY_FILE` → `$CREDENTIALS_DIRECTORY/iris-infer-api-key` → `api_key_env` 指名的环境变量（保留给本地开发）。
- 当前只有一个 credential `iris-infer-api-key`；多个命名 provider 各自需要独立密钥的部署方案尚未实现（需要与 infer worker 对齐 credential 名称与配置字段）。
- 不要把密钥放到 `SetCredential=`、`Environment=`、`/etc/iris/*.toml`、kargs 或镜像层。

## 7. 升级与回滚

- `bootc upgrade` 默认下载并 staged，在关机时由 `ostree-finalize-staged.service` 应用；`--apply` 立即重启应用，`--download-only` 只下载，`--from-downloaded` 解锁已下载更新，`--check` 只查元数据。升级会原子更新 `/usr` 中的二进制、单元、默认配置与 kargs 差异。
- `bootc rollback` 切回上一个部署；有 staged 更新会被丢弃；`bootc switch` 换镜像来源，保留 `/etc`、`/var`。
- **`/var` 不回滚**：`/var/lib/iris/credstore`（密钥密文）、`/var/lib/iris-infer`、`/home`（通常指向 `/var/home`）和 linger 状态保留。
- **`/etc` 风险**：rollback 可能让 `/etc`（包括 `/etc/shells` 的新增项、`/etc/passwd` 里的用户改动、`/etc/iris/irisos.toml` 与分发出的 `/etc/iris/<模块>.toml`）回到旧部署状态；升级后也受 `/etc` 3-way merge 影响。升级或回滚后请重新运行 `sudo /usr/libexec/irisos/provision.sh`（幂等）并核对用户 shell、`/etc/shells`、linger、用户服务与凭证。
- 自动更新策略（是否启用 `bootc-fetch-apply-updates.timer`）尚未拍板，本目录不代为启用。

## 8. 验收检查清单

### 构建期（2026-12-15 已在容器里执行 `podman build` 与 `bootc container lint`，未在 bootc 主机上验证）

- `podman build -f irisos/Containerfile -t localhost/irisos:dev irisos/` 成功；其中最后的 `bootc container lint` 输出 11 通过 / 3 警告。
- 镜像内检查：`/usr/bin/{irish,khala,infer,skill,boxes}` 存在且可执行；`/usr/share/iris/irisos.toml` 存在；`/etc/shells` 含 `/usr/bin/irish`；`iris-infer.service` 已 enable；`/usr/lib/sysusers.d/iris.conf`、`/usr/lib/tmpfiles.d/iris.conf`、`/usr/lib/bootc/kargs.d/10-iris.toml` 存在；镜像内没有任何密钥文件，也不应有预先烘焙的 `/etc/ssh/ssh_host_*`（主机密钥应由运行时生成，若构建环境意外生成需删除）。
- `bootc container lint` 单独再次执行应通过。

### 运行期

| 检查项 | 命令 | 期望 |
| --- | --- | --- |
| bootc 状态 | `bootc status`（或 `bootc status --format=json`） | 当前部署与镜像来源正常；升级/回滚后可看到对应部署 |
| 主用户与 shell | `getent passwd iris iris-admin root` | `iris` shell 为 `/usr/bin/irish`；`iris-admin` 与 `root` 为 `/bin/bash` |
| 合法 shell | `grep -x /usr/bin/irish /etc/shells` | 输出 `/usr/bin/irish` |
| SELinux 标签 | `ls -lZ /usr/bin/irish /etc/shells /etc/iris/irisos.toml` | `/usr/bin/irish` 为可执行文件标签（如 `bin_t`）；未被错误标成 `default_t` |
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
| kargs | `cat /proc/cmdline` | 包含预期的 `irisos.*` 非敏感键，不含任何密钥 |
| 配置链 | `sudo cat /etc/iris/irisos.toml` 与分发出的 `/etc/iris/*.toml`，再测 `IRIS_*` 环境变量 | 优先级符合：默认 < `/etc/iris/<模块>.toml` < 用户配置/`--config` < cmdline < `IRIS_*`；每个模块只读自己的文件（旧 `/etc/iris/config.toml` 已不再被读） |

说明：各服务已实现。`provision.sh` 与服务启动、agent-card、A2A 推理（mock 模型端点）与 `irish -c` 在 Fedora Cloud 45 的 libvirt VM 里验证过，但那不是 bootc 镜像；上表涉及 bootc 启动与 SSH 交互的项需上机复核。`sftp`/`scp`、SELinux、`podman.socket` 与 boxes 沙箱仍需上机实测。

## 9. 与各服务的对接约定

以下约定写在单元/配置/脚本里；如果对应服务改变实现，需要同步修改这些文件。

### `core` 配置与凭证

- 配置加载优先级：默认值 < `/etc/iris/<模块>.toml`（irisOS 分发）< 用户配置（`--config`，缺省 `~/.config/iris/<模块>.toml`）< `/proc/cmdline` 的 `irisos.*` < `IRIS_*` 环境变量。环境变量名就是配置路径的大写、层级用双下划线：`IRIS_INFER__LISTEN`、`IRIS_KHALA__A2A__CARD_URL`、`IRIS_A2A__SANDBOX__URL`。
- 解析 `/proc/cmdline` 中 `irisos.` 前缀 token，映射到配置路径（点号层级对应 `IRIS_*` 的双下划线，命名 provider 如 `irisos.providers.fast.model` -> `IRIS_PROVIDERS__FAST__MODEL`）；只接受允许列表里的非敏感键（`provider`/`providers.<name>` 只能写 `model`、`base_url`、`timeout_secs`，`agent.temperature`、`daemon.*`、`infer.listen`/`public_url`/`db`、`storage.chats_dir`）；`base_url`/`public_url` 拒绝 userinfo、query 与 fragment；同名键后出现的覆盖先出现的，但不要依赖它在 `/proc/cmdline` 里的排列。
- 配置路径与 `--config` 语义：每个模块读自己的配置文件，不共用一份 `config.toml`：`infer` 读 `infer.toml`、`khala` 读 `khala.toml`、`irish` 读 `irish.toml`（`core::Config::load(module, path)` 与 `ConfigSources::standard(module, user)`）。`--config` 优先，否则 XDG `iris/<模块>.toml` 或 `~/.config/iris/<模块>.toml`；都叠加 `/etc/iris/<模块>.toml`；core 部分还吃 cmdline 与 `IRIS_*`；缺少文件不报错。`[khala]` 与 irish 的 `[a2a]` 不吃 cmdline。`khala` 与 `infer` **不生成默认文件**（core 已去掉 `load_or_create`；在 `/etc` 或 HOME 生成文件会盖掉 `[infer]`/`[daemon]`）；`skill`、`boxes` 各自读 `skill.toml`/`boxes.toml`，缺文件时首次运行生成默认配置。
- `Provider::api_key` 已支持：`api_key_file`（路径或 `$CREDENTIALS_DIRECTORY` 下的凭证名）→ `IRIS_API_KEY_FILE` → `$CREDENTIALS_DIRECTORY/iris-infer-api-key` → `api_key_env` 指名的环境变量。infer 服务用 `Environment=IRIS_API_KEY_FILE=%d/iris-infer-api-key`。
- `core::tool::McpServer` 支持 stdio 与 streamable HTTP，没有 Unix socket 传输；`boxes`、`skill`、`khala` 都提供 stdio 代理（`boxes mcp --tenant <id>`、`skill mcp`、`khala mcp`/`khala node-mcp`），直接用 stdio 条目即可。顶层 `[[mcp.servers]]` 字段目前没有服务读取，智能体的 MCP 写在 `[[infer.agents.mcp]]`。

### `infer`

- CLI：`infer serve --config /etc/iris/infer.toml` 常驻（单元里给出）；不生成默认配置文件。
- 运行身份/目录：作为系统用户 `iris-infer` 运行，可写 `/var/lib/iris-infer`（`StateDirectory=`）与 `/run/iris-infer`（`RuntimeDirectory=`）；`HOME=/var/lib/iris-infer`（来自 passwd 记录）；`ProtectHome=yes` 隐藏 `/home`、`/root`、`/run/user`（用户级 socket 必须经 `/run/iris/sockets` 跨 UID 通道）。
- 密钥读取：`IRIS_API_KEY_FILE` 或 `$CREDENTIALS_DIRECTORY/iris-infer-api-key`；单进程独占密钥。
- 配置字段（已定稿）：`[infer]` 的 `listen`（默认 `127.0.0.1:8787`）、`public_url`、`db`、`[[infer.clients]]`（`name` 与 `token_file`/`token_env`）、`[[infer.agents]]`（`id`/`name`/`description`/`version`/`model`/`system_prompt`/`temperature`/`allow_self`/`mcp`/`default`）、`task_mcp_commands`（默认 `khala`、`/usr/bin/khala`）。至少一个 client 与一个 agent 才能启动。
- 监听与路由：loopback HTTP；`/healthz`、`/agents/<id>/.well-known/agent-card.json`、`/agents/<id>/jsonrpc`、根卡片 `/.well-known/agent-card.json`（指向 `default` 智能体）；每客户端一个 bearer token（`[infer.clients]`），`iris-infer.service` 的 `LoadCredentialEncrypted=iris-infer-client-iris` 对应 `token_file = "iris-infer-client-iris"`。
- 不设步数/回合数/深度/上下文窗口/单任务超时硬上限；自调用默认关闭（`allow_self = false`）；取消走 `CancelTask`。
- 日志写 stderr 由 journald 收集；收到 SIGTERM 优雅关闭（`TimeoutStopSec=15`）。

### `skill`

- CLI：`skill serve --config /etc/iris/skill.toml` 常驻、`skill mcp [--config <path>]` stdio 代理（单元用 `ExecStart=/usr/bin/skill serve --config /etc/iris/skill.toml`）。
- 配置 `skill.toml`：`--config` 优先，其次 `$XDG_CONFIG_HOME/iris/skill.toml`，缺省 `~/.config/iris/skill.toml`；文件不存在时首次运行生成默认配置（所以单元指向的 `/etc/iris/skill.toml` 必须由 provision 先写好，否则 `iris` 用户写不了 `/etc`）。
- 套接字：`socket = "~/.agents/skill.sock"`，默认 `0660`；跨 UID 配 `socket_dir = "/run/iris/sockets"`、`socket_mode = "0660"`、`socket_group = "iris-services"`（文件名仍取 `socket` 的文件名）。索引库 `db = "~/.agents/skill.db"`；多根 `[[roots]]` 见 `crates/skill/README.md`。
- 不使用 socket activation；单元为 `Type=simple`。

### `khala`

- CLI：`khala serve --config /etc/iris/khala.toml`（单元里给出）、`khala mcp [--endpoint read|write] [--socket <path>]`、`khala node-mcp --socket <path>`；全局 `--config`。
- 配置：`khala.toml` 里的 core `Config`（读 `[daemon].socket_path` 与 `[agent].retries`）+ `[khala]`（`db_dir`、`socket_mode`、`socket_dir`、`socket_group`、`node_socket_mode`、`node_socket_group`、`node_socket_dir`、`node_socket_dir_mode`）+ `[khala.a2a]`（`card_url`、`bearer_token`、`bearer_token_env`、`bearer_token_file`）；`[khala]` 不吃 cmdline；不生成默认文件。
- 存储：`[khala].db_dir` 下的 `graphs.db`、`experiences.db`、`methods.db`；`[daemon].graphs_dir` 不再扫描。
- 套接字：读端点 = `[daemon].socket_path`（`socket_dir` 非空时只换目录），写端点 = 读端点加 `.write`；默认权限 `0660`；跨 UID 配 `socket_dir = "/run/iris/sockets"` + `socket_group = "iris-services"`，节点套接字用 `node_socket_dir = "/run/iris/sockets/khala-nodes"`、`node_socket_group = "iris-services"`、`node_socket_dir_mode = "0750"`。
- 不持 provider key：节点推理经 A2A 交 `infer`，凭据从 `/etc/iris/a2a.env` 的 `IRIS_KHALA_A2A_TOKEN` 读（`iris-khala.service` 的 `EnvironmentFile=-/etc/iris/a2a.env`）。

### `boxes`

- CLI：`boxes serve --config /etc/iris/boxes.toml` 常驻、`boxes mcp --tenant <id>` stdio 代理（单元用 `ExecStart=/usr/bin/boxes serve --config /etc/iris/boxes.toml`）。
- 配置 `boxes.toml`：`--config` 优先，其次 `$XDG_CONFIG_HOME/iris/boxes.toml`，缺省 `~/.config/iris/boxes.toml`；文件不存在时生成默认（所以单元指向的 `/etc/iris/boxes.toml` 必须由 provision 先写好）。
- 套接字：`socket_path = "~/.agents/boxes.sock"`，默认 `0660`；跨 UID 配 `socket_dir = "/run/iris/sockets"`、`socket_mode = "0660"`、`socket_group = "iris-services"`（文件名仍取 `socket_path` 的文件名）；`podman_socket` 缺省由 `XDG_RUNTIME_DIR`/uid 推导。
- 租户授权：`boxes serve` 按连接方的 `SO_PEERCRED` uid 判定能不能访问前言的租户，默认只允许运行它的 `iris` 用户；系统级 `infer`（`iris-infer` uid）能访问 `boxes mcp --tenant iris`，要在 `boxes.toml` 里把 `iris-infer` 的 uid 写进 `[tenants.iris] uids = [...]`（列表非空时完全按列表校验，`iris` 自己要显式写上）。
- 依赖用户级 rootless `podman.socket`（`$XDG_RUNTIME_DIR/podman/podman.sock`）；`iris-boxes.service` 用 `Wants=podman.socket`、`After=podman.socket` 声明依赖（没有单独 drop-in），provisioning 另外 `systemctl --user enable --now podman.socket`。
- 需要 user namespace、`newuidmap/newgidmap` 与 subuid/subgid；不要给它加会阻断 rootless Podman 的加固（`NoNewPrivileges=yes`、严格 `ProtectSystem=` 等）。
- 沙箱镜像由运行时管理；不要在 bootc 镜像构建期执行 `podman pull/build`；预载/离线镜像策略尚未实现。

### `irish`

- 已 shell 化：外壳内核用 `brush-core` + `brush-builtins` + `brush-interactive`，不 `exec` 回退到 bash（决策明确不接受 bash 分发器）。
- 登录 shell 语义：`argv[0]` 前导 `-` 与 `-l/--login`；`-c 命令 [名字 [参数]]`（`-c` 后第一个非选项是 `$0`，其余是位置参数）；`-lc` 合写；脚本 `irish 脚本 [参数...]`；`-s` 或 stdin 非终端时从标准输入读命令；这些路径只走 shell，不解析 AI 前缀。
- 交互壳：默认命令模式；`! 问题` 走沙盒智能体，`^ 问题` 走本机智能体，`$ 命令` 强制按 shell 执行，`?` 在默认命令与默认聊天之间切换；`-p/--print 问题` 调一次 AI（`--local` 走本机），`-h`/`-V`。
- AI 聊天通过 A2A 调 `infer`；irish 不跑模型、不持密钥、不装配工具。配置读 `irish.toml` 的 `[a2a]`（`default_mode`、`[a2a.sandbox]`、`[a2a.local]` 的 `url` 与 `token_env`），缺省 `~/.config/iris/irish.toml`，低优先级叠加 `/etc/iris/irish.toml`；token 只从环境变量读（`/etc/profile.d/iris-a2a.sh` 加载 `/etc/iris/a2a.env`）。
- 作为登录 shell 时不要求模型/A2A 就绪：普通命令、`ssh host true`、`scp`/`sftp` 不依赖 infer；连不上只在真正提问时报错。
- root 与 `iris-admin` 不把 shell 改为 irish；`/etc/shells` 同时保留 `/bin/bash`、`/bin/sh` 与 `/usr/bin/irish`。

## 10. 已知风险与未实现依赖

| 项 | 影响 | 现状/后续 |
| --- | --- | --- |
| 服务已实现，bootc 镜像未启动验证 | 在 Fedora Cloud 45 的 libvirt VM（非 bootc 镜像）里验证过 provision、四个服务 active、agent-card 与 mock 模型端点下的 A2A 推理；bootc 镜像本身未启动验证 | 代码已落地并有单测；`provision.sh` 把 `/etc/iris/irisos.toml` 分发到 `/etc/iris/{infer,khala,irish,skill,boxes}.toml` |
| `irish` 登录 shell 场景未在 bootc 主机验证 | getty/sshd、scp/sftp、脚本、非 TTY 需上机实测 | 已 shell 化（brush）：普通命令直接执行，`!`/`^`/`?` 走 A2A 聊天；libvirt VM 验证过 `irish -c` 与 `irish -p "! ..."` |
| `core` cmdline 与凭证读取已实现 | `irisos.*` 只接受允许列表里的键（`provider`/`providers.<name>` 只能写 `model`/`base_url`/`timeout_secs` 等，`api_key_env` 不在列）；URL 类拒绝 userinfo/query/fragment；同名键后者覆盖前者 | 已实现并有单测；infer 从 `IRIS_API_KEY_FILE` / `$CREDENTIALS_DIRECTORY/iris-infer-api-key` 读密钥 |
| `khala` 已改为 A2A 交给 infer | 图存储改 SQLite 三库、节点作用域凭据进 A2A 请求 metadata；`[khala]` 段需配置 `card_url` 与 token | 已实现并有单测；libvirt VM 的 mock 模型端点下跑过 A2A 链路，真实模型未跑 |
| `iris-infer` 系统服务与用户级 MCP 端点互通 | `ProtectHome=yes` 隐藏 `/home`、`/root`、`/run/user`，infer 读不到用户家目录与 `$XDG_RUNTIME_DIR` 下的 socket | 已建跨 UID 通道：共享组 `iris-services` + `/run/iris/sockets`，各服务配 `socket_dir`/`socket_mode`/`socket_group`（见 §4.2）；`provision.sh` 生成的 `[infer]` 智能体尚未挂 MCP 工具 |
| `/etc/passwd` 与 rollback | 人类用户在 provisioning 创建于 `/etc/passwd`；rollback 可能回退 `/etc` 改动（shell、用户、`/etc/shells`、`/etc/iris/irisos.toml`） | `/var` 中的密钥和 linger 不受影响；升级/回滚后重跑 `provision.sh` 并核对。不要在镜像里创建人类用户 |
| kargs 内置参数与机器覆盖 | 移除镜像内置 kargs 是 bootc undefined behavior；同名 key 可能重复，顺序不宜依赖 | 改默认值请在构建前改 `10-iris.toml`；需要机器覆盖时避免内置同名键；core 解析是同名键后者覆盖前者 |
| 二进制 glibc/架构不匹配 | nix devShell 产物在 Fedora bootc 45 上可能无法启动 | `Containerfile` 安装 `patchelf` 并把五个二进制的解释器与 RPATH 改回 `/lib64:/usr/lib64`；2026-12-16 在 Fedora 45 容器里验证可运行；bootc 主机未验证 |
| systemd credentials 与硬件/重装 | 默认 TPM2+host key 绑定；重装/换机后密文无法解密，需要重新注入；没有自动轮换/密钥服务 | 文档给出注入/轮换流程；无 TPM2 时退化为 `/var/lib/systemd/credential.secret`（root-only）；多 provider 多密钥未实现 |
| `/usr/bin/skill` 名称冲突 | 覆盖 procps-ng 的 `skill(1)` 信号工具；依赖该工具的用户脚本会行为变化 | 按决策二进制名保持 `skill`；README 与 Containerfile 已注明 |
| SELinux | 自定义目录/文件可能标签不对；`/etc/iris/irisos.toml` 与分发出的文件由管理员/provision 创建，标签可能需 `restorecon` | 二进制放 `/usr/bin`，不在构建期 `chcon`；上机验证 `ls -Z` 与 enforcing 模式 |
| rootless Podman 环境 | 缺 subuid/subgid、cgroup v2、用户 namespace 或 `podman.socket` 时 boxes 失败 | `provision.sh` 检查/补齐 subuid/subgid、启动 `user@<uid>.service` 并启用 `podman.socket`；上机用 `podman info` 验证；沙箱镜像未预载 |
| SSH 初始访问 | 镜像不包含密码/SSH 密钥；root 账户初始无可用凭证 | 通过控制台或安装器注入 root 公钥；provisioning 用 `--ssh-key-file` 或 `passwd`；`sshd` 已在镜像中 enable，主机密钥运行时生成 |
| 自动更新策略 | 是否启用 `bootc-fetch-apply-updates.timer` 未定；自动更新可能影响手动 rollback | 本目录不启用自动更新 timer；由运维决定 |
| 多用户/多租户 | 当前按单主用户 `iris` appliance 设计；`infer` 监听的 loopback HTTP 对本地所有用户可见 | 客户端 bearer token 已由 `[infer.clients]` 配置；多用户隔离/TLS 未做，研究待确认问题 1、5 |
| `/var` 中的凭证与升级 | `/var` 不随镜像更新，镜像里的 `/var` 内容只在首次安装生效；凭证密文不会回滚 | 密文在 `/var/lib/iris/credstore`；tmpfiles 在启动时创建目录 |

## 11. 校验与未验证项

静态校验记录（标「本次重跑」的是文档修订时重新执行过的）：

- TOML（本次重跑）：用 Python `tomllib` 解析 `irisos/config/irisos.toml`、`irisos/kargs/10-iris.toml` 与 `docs/examples/{infer,khala,irish}.toml`，均通过；`irisos.toml` 得到 `provider`/`agent`/`daemon`/`khala`/`khala.a2a`/`skill`/`boxes`/`a2a`/`a2a.sandbox`/`a2a.local`/`infer`/`infer.clients`/`infer.agents` 键，`10-iris.toml` 得到 `kargs` 键。字段与当前 `core::Config`（`provider`/`providers`/`agent`/`storage`/`mcp`/`daemon`/`infer`）、`khala::config::KhalaConfig`（`[khala]` 与 `[khala.a2a]`）与 `irish` 的 `[a2a]` 人工对照核对。
- 分发改写（本次重跑）：把 `irisos/config/irisos.toml` 用 `provision.sh` 里的同一段 awk 分到临时目录，再用 `tomllib` 解析生成的 `{infer,khala,irish,skill,boxes}.toml`，均通过；键分别是 `infer`/`provider`、`daemon`/`agent`/`khala`、`a2a`、`socket`/`socket_mode`、`socket_path`/`socket_mode`。
- shell：`bash -n irisos/provision.sh` 本次重跑通过；`shellcheck -s bash irisos/provision.sh`（ShellCheck 0.11.0 经 `nix shell nixpkgs#shellcheck`）之前记录退出码 0，本次环境没有 shellcheck，未重跑。
- systemd unit：之前用 `systemd-analyze verify --man=no` 校验过，退出码 0（宿主机缺 `/usr/bin/{infer,khala,boxes}` 时只报预期错误，把 `ExecStart` 换成 `/bin/true` 后无错误）；本次环境没有 systemd-analyze，未重跑。
- sysusers（本次重跑）：在临时 root 中用 `systemd-sysusers --root=<temp>` 应用 `irisos/sysusers/iris.conf`，退出码 0，创建 `iris-services` 组（验证环境 GID 999）与 `iris-infer` 用户/组（UID/GID 998，home `/var/lib/iris-infer`，`iris-services` 成员包含 `iris-infer`）。
- tmpfiles：之前记录过 `irisos/tmpfiles/iris.conf` 能被 `systemd-tmpfiles` 解析并创建 `/var/lib/iris`（0755）与 `/var/lib/iris/credstore`（0700）；后来新增的 `/run/iris/sockets` 行本次环境没有 `systemd-tmpfiles`，未复核。
- Containerfile：人工核对指令序列、COPY 源路径、enable 与 lint 顺序；没有用容器构建器解析或执行。没有新增 YAML 文件。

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
- bootc 文档：<https://bootc.dev/bootc/building/bootc-kernel-arguments.7.html>、<https://bootc.dev/bootc/building/bootc-users-and-groups.7.html>、<https://bootc.dev/bootc/building/bootc-building-images.7.html>、<https://bootc.dev/bootc/bootc-filesystem.7.html>
- systemd：`systemd.exec(5)`、`systemd-creds(1)`、`sysusers.d(5)`、`tmpfiles.d(5)`、`systemd.unit(5)`
