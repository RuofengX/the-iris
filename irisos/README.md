# irisOS 部署与镜像打包

本目录存放 irisOS 的部署文件：Fedora bootc 45 基础镜像的 `Containerfile`、systemd 系统/用户单元、sysusers/tmpfiles、内核启动参数（kargs）配置、默认配置与首次启动 provisioning 脚本。

依据：`docs/research/overview.md` 的 2026-12-15 决策记录与 `docs/research/irisos.md` 的详细草案/风险。

当前状态（重要）：

- 这些部署文件本身已准备并做了静态校验（见「校验与未验证项」），但**没有实际构建过 bootc 镜像，也没有在 bootc 主机上运行验证过**。
- 工作区已实现 `core`、`infer`、`skill`、`boxes`、`khala` 与 shell 化的 `irish`（brush）；`irisos/config/config.toml` 中的 `[infer]` 仍需按需填写（默认全注释：至少一个 client 与一个 agent 才能启动）。本目录仍包含对实现的假设，见「对其他 worker 的假设与待对齐项」。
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
| `irisos/config/config.toml` | `/usr/share/iris/config.toml` | 镜像默认配置；机器本地覆盖放 `/etc/iris/config.toml` |
| `irisos/kargs/10-iris.toml` | `/usr/lib/bootc/kargs.d/10-iris.toml` | 启动参数非敏感模型配置示例（`irisos.*`） |
| `irisos/systemd/system/iris-infer.service` | `/usr/lib/systemd/system/iris-infer.service` | 系统服务；唯一持有 provider API key |
| `irisos/systemd/user/iris-skill.service` | `/usr/lib/systemd/user/iris-skill.service` | 用户服务（`systemd --user`） |
| `irisos/systemd/user/iris-khala.service` | `/usr/lib/systemd/user/iris-khala.service` | 用户服务（`systemd --user`） |
| `irisos/systemd/user/iris-boxes.service` | `/usr/lib/systemd/user/iris-boxes.service` | 用户服务；依赖用户级 rootless `podman.socket` |
| `irisos/sysusers/iris.conf` | `/usr/lib/sysusers.d/iris.conf` | 系统用户 `iris-infer`（不创建人类用户） |
| `irisos/tmpfiles/iris.conf` | `/usr/lib/tmpfiles.d/iris.conf` | `/var/lib/iris` 与 `/var/lib/iris/credstore` 目录 |
| `irisos/provision.sh` | `/usr/libexec/irisos/provision.sh` | 首次启动 provisioning（不自动执行，手动以 root 运行） |

## 2. 关键设计决定

- **基础镜像**：Fedora bootc 45（`quay.io/fedora/fedora-bootc:45`）。正式构建必须固定 digest；`Containerfile` 里的 tag 只是可替换占位（可用 `--build-arg BASE_IMAGE=...` 覆盖）。
- **服务形态**：二进制直接放 `/usr/bin`，随 OS 镜像原子升级/回滚，不在构建期嵌套 `podman pull/build`。`infer` 是系统服务；`skill`、`khala`、`boxes` 是主用户 `iris` 的 `systemd --user` 服务（配合 linger）；`irish` 不是常驻服务，而是登录 shell。
- **配置优先级**（core 配置链，最终以实现为准）：默认值 < `/usr/share/iris/config.toml` < `/etc/iris/config.toml` < `/proc/cmdline` 的 `irisos.*` < `IRIS_*` 环境变量。
- **模型配置走内核启动参数**：`irisos.provider.model`、`irisos.provider.base_url`、`irisos.provider.api_key_env`，命名 provider 如 `irisos.providers.fast.model`。只放非敏感短值；**绝不放密钥**。`api_key_env` 只是环境变量名，不是密钥值。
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

1. 应用 `systemd-sysusers`，确认系统用户 `iris-infer`；创建/修正 `/var/lib/iris`（0755 root:root）与 `/var/lib/iris/credstore`（0700 root:root）。
2. 创建/修正主用户 `iris`（`useradd -m -s /usr/bin/irish iris`；已存在则确保 shell 为 `/usr/bin/irish`），并确保 `/etc/subuid`、`/etc/subgid` 有 rootless Podman 需要的范围（Fedora 的 `useradd` 默认自动分配；脚本会检查并在缺失时用 `usermod --add-subuids/--add-subgids` 兜底）。
3. 创建/修正 break-glass 管理员 `iris-admin`（shell `/bin/bash`，加入 `wheel` 组）；root 的 shell 不修改，只检查并提示。
4. 确保 `/etc/shells` 包含 `/usr/bin/irish`。
5. 开启 `loginctl enable-linger iris`，启动 `user@<uid>.service`，然后以 `iris` 用户执行 `systemctl --user`：启用 `podman.socket`、`iris-skill.service`、`iris-khala.service`、`iris-boxes.service` 并立即启动。
6. 注入 API key：如果 `--api-key-file` 未提供且 credstore 已有密文则保留并重启 `iris-infer.service`；否则在交互终端提示输入（不回显）或提示手动命令；成功写入后 `chmod 0600` 并重启 `iris-infer.service`。
7. 可选安装 SSH 公钥（`--ssh-key-file`），最后打印验收命令。

注意：首次启动时如果还没有注入凭证，`iris-infer.service` 会因 `LoadCredentialEncrypted` 找不到密文而启动失败（systemd 会按启动限制重试后停止）；`provision.sh` 注入密钥并 `systemctl restart` 后再正常启动。

选项：

| 选项 | 作用 |
| --- | --- |
| `--api-key-file <path>` | 从文件读取 provider API key（去行尾 CR/LF），用 `systemd-creds encrypt --name=iris-infer-api-key - ...` 加密写入 `/var/lib/iris/credstore/iris-infer-api-key`，并重启 `iris-infer.service`。再次提供即轮换。 |
| `--ssh-key-file <path>` | 把 OpenSSH 公钥（可多行）幂等写入 `iris` 与 `iris-admin` 的 `~/.ssh/authorized_keys`（0600，`restorecon` 如可用）。 |
| `-h`, `--help` | 显示帮助。 |

环境变量可覆盖 `PRIMARY_USER`（默认 `iris`）、`BREAKGLASS_USER`（默认 `iris-admin`）、`IRIS_SUBID_START`（默认 `524288`）、`IRIS_SUBID_COUNT`（默认 `65536`）。

脚本不设置任何用户密码；登录前请用 `passwd iris` / `passwd iris-admin` 设置密码，或用 `--ssh-key-file` 安装公钥。不要用 `bash -x` 运行脚本，避免泄露密钥。

### 4.1 A2A 接线（provision.sh 的 `setup_a2a`）

`infer` 与客户端（`irish`、`khala`）之间的 bearer token 和 `[infer]` 配置由
provisioning 自动生成：

| 位置 | 内容 | 谁读 |
| --- | --- | --- |
| `/etc/iris/a2a-token`（root:iris 0640） | 随机客户端 token，首次生成、以后复用 | 人看/手工 curl |
| `/var/lib/iris/credstore/iris-infer-client-iris` | 同一 token 的 systemd-creds 密文 | `iris-infer.service`（`LoadCredentialEncrypted`），对应 `[[infer.clients]] token_file = "iris-infer-client-iris"` |
| `/etc/iris/a2a.env`（root:iris 0640） | `IRIS_A2A_SANDBOX_TOKEN`、`IRIS_A2A_LOCAL_TOKEN`、`IRIS_KHALA_A2A_TOKEN` | `iris-khala.service`（`EnvironmentFile=`） |
| `/etc/profile.d/iris-a2a.sh`（0644） | 登录时 `set -a; . /etc/iris/a2a.env` | `irish` 登录壳（`[a2a]` 的 `token_env`） |
| `/etc/iris/config.toml` 的 `[infer]` 段 | `listen`、`db`、`[[infer.clients]] iris`、`[[infer.agents]] sandbox/host` | `infer serve` |

说明：

- `infer` 不再用 `load_or_create`：作为系统服务运行时 HOME 是自己的状态目录，
  在那里生成默认配置会盖掉 `/etc/iris/config.toml` 里的 `[infer]`。
- 生成的 `sandbox` / `host` 智能体目前**没有挂 MCP 工具**：`boxes`/`skill`/`khala`
  的套接字都在 `iris` 用户的 `~/.agents`（0600），而 infer 以 `iris-infer` 系统用户
  运行且 `ProtectHome=yes`，跨 UID 还接不上（评审已标为待解决）。需要时可把
  `[[infer.agents.mcp]]` 写进 `/etc/iris/config.toml` 的 `[infer]` 段。
- 镜像构建时用 `patchelf` 把 nix 产物的解释器/RPATH 改回系统路径；否则在 Fedora 上
  因 `/nix/store` 不存在而跑不起来。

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
- 如果镜像 kargs 与机器级 kargs 写了同一个键，启动参数里可能出现两个同名 token；core 对重复键的优先级（先出现/后出现谁生效）尚未定稿。**在实现确认前，如果需要按机器覆盖某个模型参数，建议不要在同一镜像里内置同名键**：例如把 `10-iris.toml` 改成空 `kargs = []` 或只保留不会覆盖的键再构建，或统一采用机器级 kargs。
- 因为 cmdline 优先级高于 `/etc/iris/config.toml`，所以镜像 kargs 里已经设置的键无法用 `/etc/iris/config.toml` 覆盖；`/etc/iris/config.toml` 适合放 MCP、daemon、agent 等其余配置。

### 5.2 `/etc/iris/config.toml` 机器本地覆盖

镜像默认配置在 `/usr/share/iris/config.toml`，不要直接改（`/usr` 随镜像只读更新）。需要机器本地覆盖时：

```sh
sudo install -d -m 0755 /etc/iris
sudo cp -n /usr/share/iris/config.toml /etc/iris/config.toml
# 编辑 /etc/iris/config.toml
```

`/etc/iris/config.toml` 属于 `/etc` 机器本地状态，优先级低于 cmdline 与 `IRIS_*` 环境变量。默认配置里的 MCP 示例（`khala`、`skill`、`boxes`）默认全部注释，避免未实现的服务导致启动告警；按实际 CLI 确认后再取消注释。`infer` 的配置字段尚未最终确定，默认文件只保留注释说明，不写实际键。

## 6. 密钥注入与轮换

原则：provider API key 只给 `iris-infer.service`；不进镜像、不进 `/proc/cmdline`、不进 `/etc/iris/config.toml`、不进日志。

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
- kargs 里的 `irisos.provider.api_key_env` 只是环境变量名（不含密钥值）；当前部署不通过环境变量传递密钥。若 infer 需要支持 `api_key_env` 指向的环境变量作为本地开发回退，由 infer/core worker 决定。
- 当前只有一个 credential `iris-infer-api-key`；多个命名 provider 各自需要独立密钥的部署方案尚未实现（需要与 infer worker 对齐 credential 名称与配置字段）。
- 不要把密钥放到 `SetCredential=`、`Environment=`、`/etc/iris/config.toml`、kargs 或镜像层。

## 7. 升级与回滚

- `bootc upgrade` 默认下载并 staged，在关机时由 `ostree-finalize-staged.service` 应用；`--apply` 立即重启应用，`--download-only` 只下载，`--from-downloaded` 解锁已下载更新，`--check` 只查元数据。升级会原子更新 `/usr` 中的二进制、单元、默认配置与 kargs 差异。
- `bootc rollback` 切回上一个部署；有 staged 更新会被丢弃；`bootc switch` 换镜像来源，保留 `/etc`、`/var`。
- **`/var` 不回滚**：`/var/lib/iris/credstore`（密钥密文）、`/var/lib/iris-infer`、`/home`（通常指向 `/var/home`）和 linger 状态保留。
- **`/etc` 风险**：rollback 可能让 `/etc`（包括 `/etc/shells` 的新增项、`/etc/passwd` 里的用户改动、`/etc/iris/config.toml`）回到旧部署状态；升级后也受 `/etc` 3-way merge 影响。升级或回滚后请重新运行 `sudo /usr/libexec/irisos/provision.sh`（幂等）并核对用户 shell、`/etc/shells`、linger、用户服务与凭证。
- 自动更新策略（是否启用 `bootc-fetch-apply-updates.timer`）尚未拍板，本目录不代为启用。

## 8. 验收检查清单

### 构建期（尚未在本环境执行）

- `podman build -f irisos/Containerfile -t irisos:dev irisos/` 成功，其中最后的 `bootc container lint` 通过。
- 镜像内检查：`/usr/bin/{irish,khala,infer,skill,boxes}` 存在且可执行；`/usr/share/iris/config.toml` 存在；`/etc/shells` 含 `/usr/bin/irish`；`iris-infer.service` 已 enable；`/usr/lib/sysusers.d/iris.conf`、`/usr/lib/tmpfiles.d/iris.conf`、`/usr/lib/bootc/kargs.d/10-iris.toml` 存在；镜像内没有任何密钥文件，也不应有预先烘焙的 `/etc/ssh/ssh_host_*`（主机密钥应由运行时生成，若构建环境意外生成需删除）。
- `bootc container lint` 单独再次执行应通过。

### 运行期

| 检查项 | 命令 | 期望 |
| --- | --- | --- |
| bootc 状态 | `bootc status`（或 `bootc status --format=json`） | 当前部署与镜像来源正常；升级/回滚后可看到对应部署 |
| 主用户与 shell | `getent passwd iris iris-admin root` | `iris` shell 为 `/usr/bin/irish`；`iris-admin` 与 `root` 为 `/bin/bash` |
| 合法 shell | `grep -x /usr/bin/irish /etc/shells` | 输出 `/usr/bin/irish` |
| SELinux 标签 | `ls -lZ /usr/bin/irish /etc/shells /etc/iris/config.toml` | `/usr/bin/irish` 为可执行文件标签（如 `bin_t`）；未被错误标成 `default_t` |
| linger | `loginctl show-user iris -p Linger` | `Linger=yes` |
| infer 服务 | `systemctl status iris-infer.service --no-pager`、`systemctl is-enabled iris-infer.service` | enabled 且 active（在 infer 已实现、密钥与模型配置就绪后） |
| infer 日志 | `journalctl -u iris-infer.service -b --no-pager` | 无启动失败；密钥不被打印 |
| 凭证权限 | `ls -ld /var/lib/iris /var/lib/iris/credstore; ls -l /var/lib/iris/credstore/iris-infer-api-key` | 目录 0755/0700 root:root；密文 0600 root:root |
| 用户服务 | `runuser -u iris -- env XDG_RUNTIME_DIR=/run/user/$(id -u iris) systemctl --user status podman.socket iris-skill.service iris-khala.service iris-boxes.service --no-pager` | `podman.socket` 与三个用户服务均 active（在对应二进制实现后） |
| 用户日志 | `runuser -u iris -- env XDG_RUNTIME_DIR=/run/user/$(id -u iris) journalctl --user -u iris-khala.service -b --no-pager` | 无启动失败 |
| rootless Podman | `runuser -u iris -- env XDG_RUNTIME_DIR=/run/user/$(id -u iris) podman info` | `rootless=true`、cgroup v2 正常；`/etc/subuid`、`/etc/subgid` 含 `iris` |
| SSH 非交互 | `ssh iris@<主机> true`、`ssh iris@<主机> 'printf ok'` | 均成功且输出 `ok`；退出码正确（例如 `ssh iris@<主机> 'exit 7'; echo $?` 输出 `7`） |
| SSH 交互 | `ssh -t iris@<主机>` | 进入 irish；普通命令作为 shell 命令执行，特殊前缀进入 AI |
| scp/sftp | `scp <本地文件> iris@<主机>:~/ && ssh iris@<主机> 'ls ~'`、`sftp iris@<主机>` | 文件传输正常，sftp 非交互模式可用 |
| break-glass | `ssh iris-admin@<主机>`（或控制台登录）、`sudo -i` | 得到 bash；`sudo` 正常；root shell 为 bash |
| su/sudo | `su - iris -c 'echo $SHELL'`、`sudo -i` | 走对应的 passwd shell；root 不受影响 |
| kargs | `cat /proc/cmdline` | 包含预期的 `irisos.*` 非敏感键，不含任何密钥 |
| 配置链 | `sudo cat /etc/iris/config.toml`（如有）与 `IRIS_*` 环境变量测试 | 优先级符合：默认 < `/usr/share` < `/etc` < cmdline < `IRIS_*` |

说明：各服务已在工作区实现，未在真实 bootc 主机上验证；上表涉及启动与 SSH 交互的项需上机复核。

## 9. 对其他 worker 的假设与待对齐项

以下假设写在单元/配置/脚本里，若最终实现不同需要同步修改对应文件：

### `core` 配置与凭证（另一个 worker）

- 配置加载优先级为：默认值 < `/usr/share/iris/config.toml` < `/etc/iris/config.toml` < `/proc/cmdline` 的 `irisos.*` < `IRIS_*` 环境变量。
- 解析 `/proc/cmdline` 中 `irisos.` 前缀 token，映射到 `IRIS_*`（点号层级用双下划线，命名 provider 如 `irisos.providers.fast.model` -> `IRIS_PROVIDERS__FAST__MODEL`）；重复同名 token 的处理规则需要明确并测试（当前部署文档已标为未决）。
- 服务默认配置路径与 `--config` 语义：期望 `infer serve` 默认读配置链（含 `/usr/share/iris/config.toml` 与可选的 `/etc/iris/config.toml`，缺少 `/etc/iris/config.toml` 不报错、不尝试以服务用户写入 `/etc`）；`khala`/`skill`/`boxes`/`irish` 在用户态读 XDG 配置与/或系统配置链。当前 `khala` 的 `load_or_create` 会在默认路径生成配置；系统服务 infer 不能走“在 `/etc` 创建文件”的路径。
- `Provider` 需要支持从 `IRIS_API_KEY_FILE` 或 `$CREDENTIALS_DIRECTORY/iris-infer-api-key` 读取密钥明文（当前 `Provider::api_key()` 只读环境变量）；`api_key_env` 仅作环境变量名/回退。
- `[[mcp.servers]]` 当前只支持 stdio 与 streamable HTTP，没有 Unix socket 传输；如果 `skill`/`boxes`/`khala` 只暴露用户级 Unix socket，需要各自的 `mcp` stdio 代理或新增传输支持。

### `infer`（另一个 worker）

- CLI：假设 `infer serve` 常驻运行（如最终需要 `--config /etc/iris/config.toml`，单元注释已给出替换写法，但要保证仍叠加 `/usr/share/iris/config.toml` 的镜像默认值）。
- 运行身份/目录：作为系统用户 `iris-infer` 运行，可写 `/var/lib/iris-infer`（`StateDirectory=`）与 `/run/iris-infer`（`RuntimeDirectory=`）；`HOME=/var/lib/iris-infer`（来自 passwd 记录）；`ProtectHome=yes` 隐藏 `/home`、`/root`、`/run/user`。
- 密钥读取：`IRIS_API_KEY_FILE` 或 `$CREDENTIALS_DIRECTORY/iris-infer-api-key`。
- 配置字段：`[infer]` 的监听地址、agent 列表/模型引用、state_dir、并发/超时、bearer token credential 名等尚未定稿，当前默认配置只留注释占位；部署文件不假设端口或 socket 路径。
- 监听与通信：研究草案建议本机 loopback HTTP + Bearer；若最终监听端口/协议不同，需在 README 与默认配置中补充。
- 日志写 stderr 由 journald 收集；收到 SIGTERM 优雅关闭（`TimeoutStopSec=15`）。

### `skill`（另一个 worker）

- CLI：假设支持 `skill serve` 常驻；用户单元使用 `ExecStart=/usr/bin/skill serve`。
- 配置与 socket：读 XDG 配置与/或 core 配置链；使用用户级 socket（研究草案示例 `$XDG_RUNTIME_DIR/iris/skill.sock` 0600，具体路径由实现决定）。
- 若提供 stdio 代理，约定 `skill mcp`，供 `iris` 配置 `[[mcp.servers]]` 使用（当前默认配置里是注释示例）。
- 不使用 socket activation；单元为 `Type=simple`。

### `khala`（已有部分实现）

- 当前 `crates/khala` 已实现 `khala serve` 与 `khala mcp`，默认 socket `~/.agents/khala.sock`（0600）、graphs 目录 `~/.agents/graphs`，配置默认 `~/.config/iris/config.toml` 且 `load_or_create` 会生成默认文件。
- 用户单元假设 `khala serve` 继续使用 XDG 配置/用户 socket；core 配置链加入后若 `khala` 改为读取 `/usr/share`+`/etc`，需要确认用户单元与 `khala mcp` 代理看到同一配置。
- 目标架构下 `khala` 不应持有 provider API key、节点推理经 A2A 交给 `infer`；当前实现仍自己调用模型（`Config::build_model`），在迁移完成前，部署单元不会给 `khala` 注入密钥，因此当前 `khala` 节点推理在本部署下不可用。

### `boxes`（另一个 worker）

- CLI：假设支持 `boxes serve` 常驻；用户单元使用 `ExecStart=/usr/bin/boxes serve`。
- 配置与 socket：读 XDG 配置与/或 core 配置链；用户级 socket（具体路径由实现决定）；若提供 stdio 代理，约定 `boxes mcp`。
- 依赖用户级 rootless `podman.socket`（`$XDG_RUNTIME_DIR/podman/podman.sock`）；`iris-boxes.service` 用 `Wants=podman.socket`、`After=podman.socket` 声明依赖（没有单独 drop-in），provisioning 另外 `systemctl --user enable --now podman.socket`。
- 需要 user namespace、`newuidmap/newgidmap` 与 subuid/subgid；不要给它加会阻断 rootless Podman 的加固（`NoNewPrivileges=yes`、严格 `ProtectSystem=` 等）。
- 沙箱镜像由运行时管理；不要在 bootc 镜像构建期执行 `podman pull/build`；预载/离线镜像策略尚未实现。

### `irish`（另一个 worker）

- 必须自身具备 shell 能力并兼容登录 shell（决策明确不接受 bash 回退分发器）：处理 `argv[0]` 前导 `-`（登录 shell）、`-c` 执行命令、非 TTY/非交互输入、管道/重定向/退出码、普通命令默认在本地执行、特殊前缀进入 AI；`--print` 与 shell `-c` 区分。
- 作为登录 shell 时，不能在普通 shell 命令启动前就强制要求模型配置/API key；配置或模型缺失时也不能导致无法登录/`ssh host true`/`scp`/`sftp` 失败。
- 当前 `irish` 实现仍不满足上述要求（详见 `docs/research/irish.md` 与 `crates/irish/src/main.rs`）；部署完成验收前必须先完成 irish shell 化。
- root 与 `iris-admin` 不把 shell 改为 irish；`/etc/shells` 同时保留 `/bin/bash`、`/bin/sh` 与 `/usr/bin/irish`。

## 10. 已知风险与未实现依赖

| 项 | 影响 | 现状/后续 |
| --- | --- | --- |
| `infer`、`skill`、`boxes` 已实现但未上机联调 | 未构建 bootc 镜像前，服务间联调（系统级 infer ↔ 用户级 boxes/skill/khala）未验证 | 代码已落地并有单测；`irisos/config/config.toml` 的 `[infer]` 默认为模板，需在 `/etc/iris/config.toml` 填写 clients/agents 后才能启动 |
| `irish` 已 shell 化（brush）但未上机验证 | 登录 shell 场景（getty/sshd、scp/sftp、脚本、非 TTY）未在真实主机跑 | 实现已落地：brush 执行命令，`!`/`^`/`?` 走 A2A 聊天；上机前需实测 |
| `core` cmdline 与凭证读取已实现 | `irisos.*` 只接受允许列表里的键（含 model/base_url/timeout_secs，不含 api_key_env 等）；URL 类拒绝 userinfo/query/fragment | 已实现并有单测；infer 从 `IRIS_API_KEY_FILE` / `$CREDENTIALS_DIRECTORY/iris-infer-api-key` 读密钥 |
| `khala` 已改为 A2A 交给 infer | 图存储改 SQLite 三库、节点作用域凭据进 A2A 请求 metadata；`[khala]` 段需配置 `infer` 卡片地址与 token | 已实现并有单测；真实 infer 联调未跑 |
| `infer` 系统服务与 `boxes` 用户 socket 互通 | 系统用户 `iris-infer` 无法访问 `iris` 的 `$XDG_RUNTIME_DIR` 下 0600 socket；`ProtectHome=yes` 还会隐藏 `/run/user` | 研究文档待确认问题 1；需要决定共享组 socket、系统级 boxes 或 loopback TCP 等方案，并相应调整单元 |
| `/etc/passwd` 与 rollback | 人类用户在 provisioning 创建于 `/etc/passwd`；rollback 可能回退 `/etc` 改动（shell、用户、`/etc/shells`、`/etc/iris/config.toml`） | `/var` 中的密钥和 linger 不受影响；升级/回滚后重跑 `provision.sh` 并核对。不要在镜像里创建人类用户 |
| kargs 内置参数与机器覆盖 | 移除镜像内置 kargs 是 bootc undefined behavior；同名 key 可能重复，解析优先级未定 | 改默认值请在构建前改 `10-iris.toml`；需要机器覆盖时避免内置同名键；待 core 明确重复键规则 |
| 二进制 glibc/架构不匹配 | nix devShell 产物在 Fedora bootc 45 上可能无法启动 | 上机前 `ldd` 检查或在匹配 Fedora 环境构建；研究风险表已列；未解决 |
| systemd credentials 与硬件/重装 | 默认 TPM2+host key 绑定；重装/换机后密文无法解密，需要重新注入；没有自动轮换/密钥服务 | 文档给出注入/轮换流程；无 TPM2 时退化为 `/var/lib/systemd/credential.secret`（root-only）；多 provider 多密钥未实现 |
| `/usr/bin/skill` 名称冲突 | 覆盖 procps-ng 的 `skill(1)` 信号工具；依赖该工具的用户脚本会行为变化 | 按决策二进制名保持 `skill`；README 与 Containerfile 已注明 |
| SELinux | 自定义目录/文件可能标签不对；`/etc/iris/config.toml` 由管理员创建，标签可能需 `restorecon` | 二进制放 `/usr/bin`，不在构建期 `chcon`；上机验证 `ls -Z` 与 enforcing 模式 |
| rootless Podman 环境 | 缺 subuid/subgid、cgroup v2、用户 namespace 或 `podman.socket` 时 boxes 失败 | `provision.sh` 检查/补齐 subuid/subgid、启动 `user@<uid>.service` 并启用 `podman.socket`；上机用 `podman info` 验证；沙箱镜像未预载 |
| SSH 初始访问 | 镜像不包含密码/SSH 密钥；root 账户初始无可用凭证 | 通过控制台或安装器注入 root 公钥；provisioning 用 `--ssh-key-file` 或 `passwd`；`sshd` 已在镜像中 enable，主机密钥运行时生成 |
| 自动更新策略 | 是否启用 `bootc-fetch-apply-updates.timer` 未定；自动更新可能影响手动 rollback | 本目录不启用自动更新 timer；由运维决定 |
| 多用户/多租户 | 当前按单主用户 `iris` appliance 设计；`infer` 的 loopback HTTP 对本地所有用户可见，Bearer/鉴权尚未在部署中配置 | 研究待确认问题 1、5；多用户隔离需另行设计 |
| `/var` 中的凭证与升级 | `/var` 不随镜像更新，镜像里的 `/var` 内容只在首次安装生效；凭证密文不会回滚 | 密文在 `/var/lib/iris/credstore`；tmpfiles 在启动时创建目录 |

## 11. 校验与未验证项

本次实际执行过的静态校验（结果如下）：

- TOML：用 Python `tomllib` 解析 `irisos/config/config.toml` 与 `irisos/kargs/10-iris.toml`，均通过；分别得到 `provider/agent/storage/daemon` 与 `kargs` 键。`config.toml` 的字段与当前 `core::Config`（`provider`/`providers`/`agent`/`storage`/`daemon`）及 `core::tool::McpConfig`（`[[mcp.servers]]`）示例人工对照核对；`[infer]` 字段保持注释，未写成实际键。
- shell：`bash -n irisos/provision.sh` 通过；`shellcheck -s bash irisos/provision.sh`（ShellCheck 0.11.0，经 `nix shell nixpkgs#shellcheck` 获取）退出码 0。
- systemd unit：用 nix store 中的 `systemd-analyze`（systemd 262）执行 `systemd-analyze verify --man=no`：
  - 直接校验原文件时，仅报告 lint 宿主机上不存在 `/usr/bin/infer`、`/usr/bin/khala`、`/usr/bin/boxes`（预期；镜像里才存在）；`iris-skill.service` 未报错是因为宿主机 `/usr/bin/skill` 恰好是 procps-ng 的同名工具。
  - 在临时目录把 `ExecStart` 路径临时替换为 `/bin/true` 后再次 `systemd-analyze verify --man=no`，退出码 0，无错误/警告。
- sysusers：在临时 root 中用 `systemd-sysusers --root=<temp>` 应用 `irisos/sysusers/iris.conf`，退出码 0，成功创建 `iris-infer` 用户/组（验证环境 UID/GID 999；home `/var/lib/iris-infer`）。
- tmpfiles：在临时 root 中用 `systemd-tmpfiles --root=<temp> --create` 解析 `irisos/tmpfiles/iris.conf`，配置语法被接受，创建了 `/var/lib/iris`（0755）与 `/var/lib/iris/credstore`（0700）；退出码 73 仅因为非 root 验证环境无法 `fchownat`（预期）。
- Containerfile：人工核对指令序列、COPY 源路径、enable 与 lint 顺序；没有用容器构建器解析或执行。没有新增 YAML 文件。

明确未验证（不能声称已验证）：

- 没有实际执行 `podman build` / `bootc-image-builder` 构建镜像，没有执行 `bootc container lint`。
- 没有执行 `bootc install`、`bootc upgrade`、`bootc rollback`、`bootc loader-entries`。
- 没有在 systemd PID 1 下运行这些单元，没有验证 `LoadCredentialEncrypted` 解密、`systemd-creds` TPM/host key、`StateDirectory`/`RuntimeDirectory` 创建、`systemd-sysusers`/`tmpfiles` 在 bootc 主机上的实际行为。
- 没有验证 rootless Podman、`podman.socket`、boxes 沙箱、SELinux、SSH/scp/sftp、或任何 Rust 服务二进制（infer/skill/boxes 为空桩，irish 尚未 shell 化）。
- 没有验证 `irisos/dist/` 中构建出的二进制与 Fedora bootc 45 glibc 的兼容性。

## 12. 参考

- 决策记录：`docs/research/overview.md`
- irisOS 调研与风险：`docs/research/irisos.md`
- 其他相关调研：`docs/research/infer-a2a.md`、`docs/research/irish.md`、`docs/research/skill.md`、`docs/research/toolbox.md`、`docs/research/khala.md`
- bootc 文档：<https://bootc.dev/bootc/building/bootc-kernel-arguments.7.html>、<https://bootc.dev/bootc/building/bootc-users-and-groups.7.html>、<https://bootc.dev/bootc/building/bootc-building-images.7.html>、<https://bootc.dev/bootc/bootc-filesystem.7.html>
- systemd：`systemd.exec(5)`、`systemd-creds(1)`、`sysusers.d(5)`、`tmpfiles.d(5)`、`systemd.unit(5)`
