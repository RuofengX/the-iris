# irisOS 调研报告（只读）

> 历史调研：本书记录当时的调研结论；当前实现与决策以代码和 [`overview.md`](overview.md) 为准。
> 注：下文部分建议已与现行部署不同：`irish` 已直接 shell 化（不用 bash 分发器）；
> `iris` 与 `root` 的登录 shell 都是 `/usr/bin/irish`，`iris-admin` 保留 `/bin/bash`
> 作为 break-glass；不再使用 kargs/配置文件，配置只在 systemd 单元的 `Environment=`；
> `toolbox` 已改名 `boxes`。以 `irisos/README.md` 与 `docs/design/config.md` 为准。

基线：the-iris `master 8efb8c3`。本次只读取代码、官方文档、本机参考目录和 Delta 历史线程，未修改任何文件。以下用 **【核实】** 表示有官方文档或本机代码/文件依据，用 **【建议/推测】** 表示设计建议或尚未实测的推断。

## 结论摘要

1. **bootc 可行，建议从 Fedora bootc 起步**：服务二进制直接放进 `/usr/bin`，随 OS 镜像原子升级/回滚；`toolbox` 用 rootless Podman 用户服务加 linger。不要在 Containerfile 构建阶段 `podman pull` 嵌套镜像。
2. **启动参数可以放非敏感模型配置，绝不能放 API key**：`/proc/cmdline` 默认所有本地用户可读（本机实测权限 `0444`），并持久化在 `/boot/loader/entries`、可能进入启动日志。只放 `provider/model/base_url/api_key_env 名称` 等短值；密钥用 systemd credentials，绑定 TPM/host key，且只交给 `infer` 服务。
3. **`infer` 建议做成系统服务并独占密钥**；`skill`、`khala`、`toolbox` 建议作为主用户的 `systemd --user` 服务（配合 linger）；`irish` 不是常驻服务，而是登录 shell，由 getty/sshd 按会话启动。
4. **当前 irish 不能直接设为登录 shell【历史结论，后续已实现 shell 化】**：它没有 POSIX `-c` 语义、非 TTY 下会直接 `enable_raw_mode()`、启动即要求模型配置和密钥。当时最低可行方案是增加 shell 分发入口（`-c`/非 TTY 转发给 `/bin/bash`），root 和管理员保留 bash；现行部署已改为 irish 直接 shell 化，`iris` 与 `root` 登录 shell 均为 `/usr/bin/irish`，仅 `iris-admin` 保留 `/bin/bash`（见文首注）。
5. **当前代码与目标架构还有明显缺口**：`infer`、`skill`、`toolbox` 尚未实现；`irish` 和 `khala` 目前仍直接调用模型并从环境变量读密钥；`irish` 还忽略命名 provider。部署前需要先补配置源、credential 读取和 A2A 解耦。

---

## 1. bootc 基础

### 1.1 镜像、文件系统、systemd 单元【核实】

官方文档：

- 构建总则：[Building images](https://bootc.dev/bootc/building/bootc-building-images.7.html)
- 文件系统语义：[Filesystem](https://bootc.dev/bootc/bootc-filesystem.7.html)
- 镜像要求与 SELinux：[bootc compatible images](https://bootc.dev/bootc/bootc-compatible-images.7.html)
- Base images：[Fedora/CentOS bootc Base images](https://fedora.gitlab.io/bootc/docs/bootc/base-images/)
- 派生镜像构建：[How to build derived bootc container images](https://fedora.gitlab.io/bootc/docs/bootc/building-containers/)
- 安装：[Understanding bootc install](https://bootc.dev/bootc/bootc-installation.7.html)
- 升级/回滚：[Upgrade and rollback](https://bootc.dev/bootc/bootc-upgrades.7.html)、[bootc-rollback(8)](https://bootc.dev/bootc/man/bootc-rollback.8.html)

要点：

- 官方 Base images 页当前列出：`quay.io/fedora/fedora-bootc:45`、`quay.io/centos-bootc/centos-bootc:stream9`、`quay.io/centos-bootc/centos-bootc:stream10`（开发中）。实际构建应固定 tag/digest，避免 `latest` 漂移。
- Containerfile 仍是标准 OCI 派生：`FROM <bootc-base>`、`RUN dnf install ... && dnf clean all`、`COPY` 二进制/配置/单元、`RUN systemctl enable ...`、最后 `RUN bootc container lint`。
- **构建期可写，部署后只读**：部署后 `/`、`/usr`、`/opt` 是镜像提供的只读内容；`/usr` 放二进制和静态配置，`/etc` 是机器本地持久状态（升级做 3-way merge），`/var` 持久且镜像里的 `/var` 内容只在首次安装时进入，后续镜像更新不会自动覆盖；`/run` 不应放进镜像。
- **systemd 是 PID 1**：bootc 预期 systemd 管理服务。官方文档明确：容器构建里 `systemctl start` 不起作用，`systemctl enable` 可以工作；服务按普通 systemd 单元启动。systemd 单元放 `/usr/lib/systemd/system/`，用户单元放 `/usr/lib/systemd/user/`。
- **`/etc` 的坑**：`/etc/passwd` 等文件如果被机器本地修改，后续镜像对同名文件的更新默认不会覆盖本地修改（3-way merge 本地优先）。
- **rollback 的坑**：`bootc rollback` 只调整 bootloader 条目顺序并重用旧部署；`/etc` 会回到旧部署的状态，`/var` 不会回滚。因此机器本地密钥不要只放在 `/etc`，建议放 `/var`（例如 `/var/lib/iris/...`）。
- **升级/回滚**：`bootc upgrade` 默认 A/B staged，更新在关机时由 `ostree-finalize-staged.service` 应用；`--apply` 立即重启应用，`--download-only` 只下载、`--from-downloaded` 解锁已下载更新，`--check` 只查元数据。`bootc rollback` 切回上一个部署；有 staged 更新会被丢弃。`bootc switch` 切换跟踪的镜像来源，保留 `/etc`、`/var`。`bootc status --format=json` 可供程序解析。上游有可选的 `bootc-fetch-apply-updates.timer`；是否启用需明确策略。
- **用户**：官方 Fedora bootc 文档说明 base image 默认只有 `root`，没有默认交互用户，也没有硬编码密码/SSH key。系统用户优先 `systemd-sysusers` 或 `DynamicUser=yes`；人类登录用户应在安装时或首次启动时通过安装器/cloud-init/自定义 first-boot 逻辑创建。`/etc/passwd` 在镜像构建期用 `useradd` 会导致 UID 漂移和后续 `/etc` 合并问题。

### 1.2 二进制直接跑 host systemd，还是 Podman/Quadlet 容器？【建议】

| 方式 | 适合 | 优点 | 代价/风险 |
| --- | --- | --- | --- |
| 二进制放 `/usr/bin`，host systemd unit | infer、skill、khala、irish | 最简单；随 bootc 镜像原子升级/回滚；无需拉镜像；直接访问 Unix socket、用户目录、systemd credentials | 服务间隔离靠 systemd/用户权限；需要二进制与 base glibc 匹配 |
| rootless Podman + Quadlet 用户服务 | toolbox 沙箱、需要独立镜像/依赖隔离的组件 | rootless 隔离；容器镜像可独立更新；Quadlet 与 systemd 集成 | 需要 linger、`subuid/subgid`、cgroup v2；Quadlet 不支持用 `User=`/`Group=` 以 rootless 运行（必须放用户级搜索路径）；不要在 bootc 构建期 `podman pull`（OCI whiteout 嵌套问题） |
| rootful system Quadlet | 不推荐给 toolbox | 启动简单、无需 linger | 沙箱逃逸风险大，rootful podman socket 是高价值目标 |

建议：**infer/skill/khala 用 host 二进制 + systemd；toolbox 用 rootless Podman 用户服务**。这样 OS 镜像升级即更新所有 iris 服务，只有工具沙箱镜像独立管理。

### 1.3 本机参考与旧线程【核实】

- `~/Coding/iRIS/智瞳/deploy/`：Debian 应用容器部署参考（`Containerfile` 用 `debian:bookworm-slim`，`quadlet/*.container` 是普通 Podman 容器），不是 bootc 镜像；可借鉴其 rootless Podman/socket 经验，不能直接复用 apt/glibc 方案。
- `~/Coding/a2a_gateway/quadlet/` 与 `scripts/install.sh`：rootless Quadlet 用户服务示例，使用 `~/.config/containers/systemd`、`EnvironmentFile=`、`Volume=...:ro,Z`、`Restart=always`、`WantedBy=default.target`。`install.sh` 用 `systemctl --user` 并把生成的 unit 手动链到 `default.target.wants`，说明用户态部署和 linger/自启需要额外处理。
- 旧 Delta 线程：`介绍 bootc 的核心机制`（`ksQQ62Oabql9R7y4u6Lx6iomt5LOAKupjZIBxBC4p7hGDJlHVYyNLrkdlFbY`）；`Design milestone architecture for Khala and Iris services`（`ksQQh-b_lBC9QGis_Ono4z6t1ZLOATZHF5IBxBD62J1nTahLdKfrQ9yrmkVZ`，本次目标需求来源）；`调研 AlmaLinux bootc 交付`（`ksQQGQT7yfQKTGCuKFdaKhgrXZLOAI7Ub5IBxBD62J1nTahLdKfrQ9yrmkVZ`）。

---

## 2. 启动参数与模型配置

### 2.1 bootc 如何固化和修改内核参数【核实】

来源：[Kernel arguments - bootc](https://bootc.dev/bootc/building/bootc-kernel-arguments.7.html)、[bootc loader-entries](https://bootc.dev/bootc/man/bootc-loader-entries-set-options-for-source.8.html)

- 镜像级参数放 `/usr/lib/bootc/kargs.d/*.toml`：
  ```toml
  # /usr/lib/bootc/kargs.d/10-iris.toml
  kargs = [
    "irisos.provider.model=deepseek-chat",
    "irisos.provider.base_url=https://api.deepseek.com/v1",
    "irisos.provider.api_key_env=DEEPSEEK_API_KEY",
  ]
  # 可选：match-architectures = ["x86_64"]
  ```
- 构建进镜像的 `kargs.d` 变更会在安装后生效：bootc 会把新旧参数集合的差异应用到当前 bootloader 配置，并保留机器本地参数。
- 安装时可用 `bootc install --karg=...` 注入机器本地参数（`to-filesystem` 也支持 `--karg`、`--karg-delete`）。这些成为机器本地状态。
- 当前 bootc 没有通用的“安装后修改 kargs”接口；官方文档给的做法：编辑 `/boot/loader/entries`（`/boot` 通常只读挂载，需要 `unshare -m` 后 remount rw）；`rpm-ostree kargs`（仅 ostree 后端/有 rpm-ostree 时互操作，且会新建部署）；较新的 `bootc loader-entries set-options-for-source --source iris --options "..."`（通过 BLS 扩展键追踪各来源参数，会 staging 新部署，下次重启生效；要求 ostree >= 2026.1）。
- 注意：**不要依赖删除镜像里通过 kargs.d 内置的参数**，官方文档称此为 undefined behavior。若要按机器覆盖某个模型参数，建议不要在镜像 kargs.d 里内置同名键，或把机器级覆盖放到 installer `--karg`/`loader-entries` 并明确去重/优先级规则。

### 2.2 把模型配置放 cmdline 是否安全？【核实 + 建议】

#### 已核实的安全事实

- `/proc/cmdline` 在本机权限为 `-r--r--r--`（0444），所有本地用户都能读；这通常是内核默认行为。
- 内核启动参数会被内核解析并可能输出到启动日志/控制台；bootc 的 BLS 配置持久化在 `/boot/loader/entries`，不是“只存在内存里的秘密”。
- Linux 内核文档（https://docs.kernel.org/admin-guide/kernel-parameters.html ）：内核解析到 `--` 为止；不认识的、不含 `.` 的参数会传给 init（`key=value` 进入 init 环境）；参数名中 `-` 和 `_` 等价；双引号可以保护含空格的值；整个命令行长度受 `COMMAND_LINE_SIZE` 限制，约 256–4096 字符。
- systemd `ConditionKernelCommandLine=` 可以检查某个单词或精确的 `key=value` 赋值（https://www.freedesktop.org/software/systemd/man/latest/systemd.unit.html ）；适合做“是否启用某模式”的条件，不适合作为复杂配置解析器。
- systemd credentials（https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html 、https://www.freedesktop.org/software/systemd/man/latest/systemd-creds.html ）：
  - `LoadCredential=`/`LoadCredentialEncrypted=` 把凭证放入服务的 `$CREDENTIALS_DIRECTORY`，只对被服务 UID（或 root）可读，位于只读、尽量不可换出的内存文件系统。
  - `LoadCredentialEncrypted=` 用 TPM2 key 和/或 `/var/lib/systemd/credential.secret` 加密，服务启动时才解密。
  - `SetCredential=` 的明文对非特权进程可通过 IPC 访问，**不要用它存密钥**。
  - 系统服务搜索 `/etc/credstore*`、`/run/credstore*`、`/usr/lib/credstore*`；用户服务搜索 `$XDG_CONFIG_HOME/credstore*` 等。用户级加密凭证需要 `systemd-creds encrypt --user`（systemd 256+）。

#### 建议的取舍

| 内容 | 放启动参数？ | 理由 |
| --- | --- | --- |
| `provider`/命名 provider 选择、模型名 | 可以 | 非敏感、短；但所有本地用户可见 |
| `base_url`/endpoint | 可以，但 URL 不得带 token/密码 | 可见；若 URL 带凭据等于泄密 |
| `api_key_env` 环境变量名 | 可以 | 只是变量名，不含密钥值 |
| API key、token、password | **不可以** | `/proc/cmdline` 全员可读；进 BLS、日志、快照、备份；若写进镜像 kargs.d 还会进 OCI 镜像层 |
| 多 provider 大段配置、带空格/引号的 prompt | 不建议 | 有长度限制和转义问题；应放 `/etc/iris/config.toml` 或由配置服务生成 |
| `systemd.set_credential=` 传密钥 | **不建议** | 本质仍在 kernel cmdline 中，且暴露面同上 |

### 2.3 具体落地草案【建议】

#### 命名

建议用独立前缀 `irisos.`，映射到现有 `IRIS_*` 环境变量，例如：

- `irisos.provider.model=deepseek-chat` -> `IRIS_PROVIDER__MODEL=deepseek-chat`
- `irisos.provider.base_url=https://api.deepseek.com/v1` -> `IRIS_PROVIDER__BASE_URL=...`
- `irisos.provider.api_key_env=DEEPSEEK_API_KEY` -> `IRIS_PROVIDER__API_KEY_ENV=...`
- 命名 provider 可扩展为 `irisos.providers.fast.model=...` -> `IRIS_PROVIDERS__FAST__MODEL=...`

约束值只含简单字符（建议 `[A-Za-z0-9._:/@?&=+%-]`），拒绝空白、引号、反斜杠、换行；不要依赖 shell eval。

#### 方案 A（推荐）：`core::Config` 原生读取启动参数

在 `core/src/config.rs` 的 Figment 加载链里增加一个 `kernel cmdline` 源（或先读 `/proc/cmdline` 解析成 `IRIS_*` 覆盖值），这样 `infer`、`khala`、`irish` 共享同一套解析逻辑，也避免 `irish` 登录 shell 拿不到 systemd `EnvironmentFile` 的问题。当前 `Config::load` 只有 `Toml::file` + `Env::prefixed("IRIS_")`（`crates/core/src/config.rs:230-236`），`Config::load_or_create` 会写默认文件；新增源时需明确优先级。

建议优先级：默认值 < `/usr/share/iris/config.toml` < `/etc/iris/config.toml` < `/proc/cmdline` 的 `irisos.*` < `IRIS_*` 环境变量 < CLI 参数。这个优先级需要产品确认，尤其是用户 `~/.config/iris/config.toml` 是否应覆盖启动参数。

解析伪代码：

```text
raw = read("/proc/cmdline")
tokens = split_whitespace(raw)       // 只接受简单值；必要时再实现 kernel 引号规则
for token in tokens:
    if token starts_with "irisos." and token contains "=":
        k, v = split_once(token, "=")
        rest = k["irisos.".len()..]
        if valid_segment(rest) and valid_value(v):
            env_key = "IRIS_" + rest.replace(".", "__").to_uppercase()
            result[env_key] = v
```

#### 方案 B：oneshot 服务生成 `/run/iris/kargs.env`

```ini
# /usr/lib/systemd/system/iris-kargs.service
[Unit]
Description=Generate iris model environment from kernel cmdline
After=local-fs.target
Before=iris-infer.service iris-khala.service iris-skill.service

[Service]
Type=oneshot
RemainAfterExit=yes
RuntimeDirectory=iris
RuntimeDirectoryMode=0755
ExecStart=/usr/libexec/iris-kargs /run/iris/kargs.env

[Install]
WantedBy=multi-user.target
```

生成 `/run/iris/kargs.env`（0644，**只放非敏感值**），系统服务 `EnvironmentFile=-/run/iris/kargs.env`。注意：`EnvironmentFile` 不会自动进入登录 shell 的环境；`irish` 作为登录 shell 必须直接读 `/proc/cmdline` 或 `/run/iris/kargs.env`，或在 `core` 的配置加载里读。系统服务与用户服务属于不同 manager，`Before=` 不能跨 manager 排序。

#### 密钥：只给 infer，用 systemd credentials

```sh
install -d -m 0700 /var/lib/iris/credstore
printf '%s' "$API_KEY" | systemd-creds encrypt \
  --name=iris-infer-api-key - /var/lib/iris/credstore/iris-infer-api-key
chmod 0600 /var/lib/iris/credstore/iris-infer-api-key
```

`infer.service` 片段：

```ini
[Service]
LoadCredentialEncrypted=iris-infer-api-key:/var/lib/iris/credstore/iris-infer-api-key
Environment=IRIS_API_KEY_FILE=%d/iris-infer-api-key
# 应用直接读 $CREDENTIALS_DIRECTORY 下的文件更干净
```

说明：

- 默认 `systemd-creds encrypt` 会用 TPM2 和/或 host key；无 TPM 时退化为 `/var/lib/systemd/credential.secret`（root-only）。机器重装后需要重新注入。
- 放 `/var` 是因为 `bootc rollback` 不会回滚 `/var`，而 `/etc` 可能回到旧部署。
- 当前 `Provider::api_key()` 只读环境变量（`crates/core/src/config.rs:94-98`，`irish/src/main.rs:149-151`，`khala/src/daemon/registry.rs:155` 的 `Config::build_model`），**没有 credential 文件支持**。落地需要给 `Provider` 增加 `api_key_file`/credential 读取，或让 infer 原生读 `$CREDENTIALS_DIRECTORY`。
- **目标架构下，irish/khala/skill/toolbox 都不应持有 provider API key**：它们只连接 infer，由 infer 唯一持有上游密钥。

---

## 3. systemd 服务编排

### 3.1 各服务的建议形态【建议】

| 服务 | 建议单元 | 运行用户/权限 | 启动与依赖 | 重启/停止 | 日志 | 备注 |
| --- | --- | --- | --- | --- | --- | --- |
| **infer** | 系统服务 `iris-infer.service`；可选 `iris-infer.socket` | 专用系统用户 `iris-infer` 或 `DynamicUser=yes`；只有它可读 `iris-infer-api-key` credential | `After=network-online.target`；可选 socket activation；如多用户，socket 放 `/run/iris-infer/infer.sock`，组权限 `iris`、`SocketMode=0660` | `Restart=on-failure`、`RestartSec=2`、`TimeoutStopSec=15` | 系统 journald | 建议独占 API key；A2A 端口/Unix socket 与鉴权需先确定；当前代码未实现 |
| **skill** | 用户服务 `iris-skill.service`（`systemd --user`），可选用户 `.socket` | 主用户自己；`$XDG_RUNTIME_DIR/iris/skill.sock` 0600 | `After=default.target`；`WantedBy=default.target`；socket activation 可 `WantedBy=sockets.target` | `Restart=on-failure`、`RestartSec=2` | 用户 journald | 需要零拷贝读取用户传统 skills 目录，因此天然是用户服务 |
| **khala** | 用户服务 `iris-khala.service`；`khala mcp` 不是服务 | 主用户；现有 `bind_unix` 强制 socket 0600 | `khala serve` 常驻；`WantedBy=default.target`；当前服务自己 bind socket，不支持 socket activation | `Restart=on-failure`、`TimeoutStopSec=15`；khala 处理 SIGTERM 并清理 socket | 用户 journald；日志写 stderr | 状态在 `~/.agents/khala.sock`、`~/.agents/graphs`，天然用户态；`khala mcp` 是每个客户端按需启动的 stdio 代理，不建 unit |
| **toolbox** | 用户服务 `iris-toolbox.service`，rootless Podman | 主用户；rootless podman socket（用户级 `podman.socket`）；需要 `subuid/subgid`、cgroup v2 | `Requires=podman.socket`/`After=podman.socket`（用户 unit）；`WantedBy=default.target` | `Restart=on-failure`；不要误套限制 rootless 的沙箱选项 | 用户 journald | 不要用 rootful system Quadlet；Quadlet 若用于固定容器，文件放 `/etc/containers/systemd/users/<uid>` 或 `/usr/share/containers/systemd/users/`，且 Quadlet 不支持 `User=` 以 rootless 运行 |
| **irish** | **不建常驻服务** | 登录用户会话 | 由 `agetty -> login -> /etc/passwd shell` 或 `sshd -> 用户 shell` 启动 | 不适用 | 交互终端输出；不做 daemon 日志 | 若未来需要后台 agent，应归到 infer 或单独 daemon，不是 irish 服务 |

### 3.2 system vs user、linger 与 bootc【核实 + 建议】

- **systemd --user + linger**：`loginctl enable-linger <user>` 让用户 manager 在启动时拉起，并在注销后保留长时间运行的服务（https://www.freedesktop.org/software/systemd/man/latest/loginctl.html ）。对 headless OS，必须给主用户开启 linger。
- **镜像里不能运行 user manager**：构建阶段无法 `systemctl --user enable`。用户单元用 `[Install] WantedBy=default.target`，在首次启动/provisioning 时执行 `systemctl --user enable`，或借助 user preset/符号链接；Quadlet 由 Podman generator 处理 `[Install]` 段。
- **跨 manager 依赖**：系统 unit 和用户 unit 属于不同 manager，`Before=`/`After=` 不能跨 manager 排序；用 socket activation、Unix socket 重试/等待或由应用处理连接失败。
- **socket activation**：`infer`/`skill` 适合从设计上支持（`sd_listen_fds` / Rust `listenfd`），当前代码未实现。`khala` 当前自己 `bind_unix` 并强制 0600，不支持接 fd；在改造前不要给它配 `.socket`，直接 `Type=simple`。
- **journald**：系统服务默认进 journald；用户服务进用户 journald，用 `journalctl --user -u <unit>` 查看。当前 `khala`/`irish` 日志都写 stderr，适合由 systemd 捕获；`irish` 交互 TUI 不走 journald。要重启后保留日志需确保 journal 存储持久化（`/var/log/journal`）。
- **依赖顺序**：`iris-kargs.service` 先于系统服务；`infer` 可 `After=network-online.target`；`toolbox` 依赖用户 `podman.socket`；同一用户 manager 内 `skill`/`khala`/`toolbox` 无强依赖，可并行 `WantedBy=default.target`；`irish` 作为 shell 应在服务未就绪时容忍连接失败（当前 irish 对 MCP 连不上只警告，`crates/irish/src/main.rs:119-130`）。
- **权限与加固**：`infer` 系统服务可加 `NoNewPrivileges=yes`、`ProtectSystem=strict`、`ProtectHome=yes`、`PrivateTmp=yes`、`StateDirectory=iris-infer`、`RuntimeDirectory=iris-infer`；`skill`/`khala` 用户服务本身非 root，可选择性加固但需保留用户目录读写；`toolbox` 依赖 user namespace、rootless podman 和 `newuidmap`，**不要盲目套用 `NoNewPrivileges`/严格 `ProtectSystem`**；不要将 rootless podman socket 暴露给沙箱容器，不要用 rootful podman 作为 toolbox 后端。

### 3.3 当前代码对服务化的影响【核实】

- `irish` 目前没有 `--config` 参数，只按 `XDG_CONFIG_HOME/iris/config.toml` 或 `~/.config/iris/config.toml` 读取（`crates/irish/src/main.rs:70-71`、`:193-199`；`crates/core/src/config.rs:268-274`）。系统服务可用 `khala --config /etc/iris/config.toml`，但 irish 若要读系统配置需增加 `--config`/环境变量或改默认路径。
- `khala serve` 默认把 socket 和 graphs 放 `~/.agents`；作为系统服务运行需显式设 `IRIS_DAEMON__SOCKET_PATH`、`IRIS_DAEMON__GRAPHS_DIR`，并保证服务用户有 `HOME` 或绝对路径；当前 socket 固定 0600，不适合多用户共享。
- `irish` 当前直接使用 `config.provider`，不解析命名 `providers`（`crates/irish/src/main.rs:141-159`）；`khala` 使用 `Config::build_model` 并直接调用模型（`crates/khala/src/daemon/registry.rs:155`）。目标架构中的“khala 经 infer 推理、irish 走 A2A”尚未实现。

---

## 4. 系统默认 shell 改为 irish

### 4.1 登录链与当前 irish 的限制【核实】

- 登录链：`agetty` 默认调用 `/bin/login`（https://man7.org/linux/man-pages/man8/agetty.8.html ）；`login` 使用 `/etc/passwd` 中的 shell 字段（https://man7.org/linux/man-pages/man5/passwd.5.html ）。`/etc/passwd` 的 shell 为空时用 `/bin/sh`，指向不存在程序则无法登录。
- OpenSSH：`sshd` 对非交互命令或交互登录都使用用户登录 shell；**带命令时通过用户 shell 的 `-c` 选项执行**（https://man.openbsd.org/sshd.8 ）。因此把登录 shell 设为 irish 后，`ssh host ls`、`scp`、`rsync`、`sftp` 等都经过 irish。
- `su` 使用目标用户的 passwd shell；如果目标 shell 不在 `/etc/shells` 中，被视为 restricted shell，`su --shell` 和 `SHELL` 环境变量会被忽略（非 root）（https://man7.org/linux/man-pages/man1/su.1.html ）。`/etc/shells` 也被 `chsh`、`pam_shells` 等使用（https://man7.org/linux/man-pages/man5/shells.5.html ）。
- 当前 `irish`：
  - CLI 只有 `--allow-shell`、`--print/-p`、提示词位置参数（`crates/irish/src/main.rs:35-47`），没有 POSIX shell 的 `-c`、`-l`、重定向、管道、变量展开、作业控制等语义。
  - `main` 在解析参数后立即加载配置、`Session::build`（要求模型名和 API key）、创建 chats 目录，然后才分支到 `--print` 或 TUI（`crates/irish/src/main.rs:68-105`）。缺模型/密钥时登录 shell 会直接失败。
  - `--print` 是“一次性问模型并打印回答”，不是执行 shell 命令；且仍要求配置/密钥。
  - `tui::run` 无条件调用 `enable_raw_mode()`（`crates/irish/src/tui/mod.rs:483-492`），非 TTY 会失败；它也没有检测 `TERM=dumb`、stdin/stdout 是否为 TTY。
  - 正常退出返回 `Ok(())`（退出码 0）；异常错误经 `main -> Result` 返回 1。作为登录 shell，如果用户无法退出 TUI 或终端不支持内联视口，可能锁死会话。
  - 当前 `irish` 没有本地 shell 命令执行能力（默认 `--allow-shell` 关闭），意味着作为默认 shell 时连 `ls`、`git` 都要通过模型工具执行。

### 4.2 方案比较【建议】

| 方案 | 做法 | 优点 | 问题 | 结论 |
| --- | --- | --- | --- | --- |
| A. 直接把 `/usr/bin/irish` 设为登录 shell | passwd shell 指向 irish | 完全符合“默认 shell 是 irish” | 当前会破坏 ssh -c、scp、sftp、su、脚本、非 TTY 登录、无模型配置时无法登录 | **暂不可行**，除非先让 irish 实现完整 shell 兼容层 |
| B. irish 内建 shell 分发（或包装器） | 交互 TTY 且无参数 -> irish TUI；有参数/`-c`/非 TTY -> `exec /bin/bash "$@"` | 保留默认 shell 为 irish；非交互完全兼容 bash；退出码由 exec 保留 | 需要处理 argv[0] 前导 `-`、参数识别、`--print` 显式调用、`TERM` 回退 | **推荐最低可行方案** |
| C. 保持 bash 为登录 shell，在交互 TTY 的 profile 里启动 irish | `/etc/profile.d` 检测 `-t 0`/`-t 1` 后 exec irish | 最安全，不破坏 ssh 非交互、sudo、脚本 | 不是字面上的 `/etc/passwd` 默认 shell；非交互登录不经过 irish；用户仍需要 bash 基础 | 可作为过渡或备选 |
| D. 用 systemd 服务/PAM 启动 irish 代替登录 shell | `irish-session.service`/getty 自定义 login program | 看似“systemd 登录集成” | 会破坏 PAM、会话、TTY、审计，复杂度高 | **不推荐** |

推荐方案 B 的具体形态（可做成 Rust 内部分发，也可先用包装脚本，稳定后把 passwd shell 指向它）：

```sh
#!/bin/sh
# 登录 shell 分发器：交互式 TTY 启动 irish，其余全部交给 bash
# 注意：login/getty 可能令 argv[0] 为 "-irish-shell"，但 $# 仍为 0
if [ "$#" -gt 0 ] || [ ! -t 0 ] || [ ! -t 1 ] || [ "${TERM:-dumb}" = "dumb" ]; then
    exec /bin/bash "$@"
fi
exec /usr/bin/irish-tui
```

若要求 passwd shell 必须字面是 `/usr/bin/irish`，让这个 `/usr/bin/irish` 作为分发器，TUI 放在 `/usr/libexec/irish-tui`。无论哪种方式，都要确保：

- **历史建议已被现行部署取代**：现在是 `iris` 与 `root` 的登录 shell 均为 `/usr/bin/irish`（`irish` 自身 shell 化），另建 `wheel` 组 break-glass 管理员 `iris-admin` 保留 `/bin/bash`；见 `irisos/README.md` 与 `provision.sh`。
- **`/etc/shells` 同时保留 `/bin/bash`、`/bin/sh`，并加入 `/usr/bin/irish`（或包装器路径）**，避免 PAM/chsh/su 把 irish 当 restricted shell。
- **`sshd` 非交互测试必须通过**：`ssh user@host true`、`ssh user@host 'printf ok'`、`scp`、`sftp`、`rsync`；依赖分发器把 `-c` 交给 bash。
- **sudo/su**：`sudo -i` 走 root 的 passwd shell（现行部署为 `/usr/bin/irish`）；`sudo -u iris -s` 会走 iris 的 shell；不要全局改 `/etc/default/useradd` 的 `SHELL=`，只对指定主用户设置 `-s`。
- **TTY 与失败回退**：irish 应在 `stdin/stdout` 不是 TTY、`TERM=dumb`、配置/密钥缺失或内联视口初始化失败时回退到 bash（或明确提示后退出）。
- **`--print` 保留为显式 CLI**，不等于 shell `-c`；在 shell 分发器方案下，需要 `--print` 可直接调用 `/usr/bin/irish` 的 TUI 路径（或单独保留 `irish-cli`）。
- **退出码**：`-c` 交给 bash 时用 `exec` 保留原退出码；交互 TUI 退出返回 0；`--print` 失败返回非零。
- **SELinux**：`/usr/bin/irish` 放 `/usr/bin`，bootc 会从镜像策略动态打标签；不要在 Containerfile 里 `chcon`（官方文档明确 OCI 层不支持 `security.selinux` xattr，`chcon` 也不会按预期生效）；自定义路径用 `semanage fcontext -a -t bin_t '/path(/.*)?'` 或用 `/usr/bin`。

### 4.3 `/etc/passwd` 与 `/etc/shells` 在 bootc 里的管理【核实 + 建议】

- 官方 bootc 用户文档明确：`useradd` 在构建期创建用户会导致 UID/GID 漂移；系统用户优先 `systemd-sysusers` 或 `DynamicUser=yes`；人类用户建议在安装时/首次启动通过 Anaconda、bootc-image-builder config、cloud-init 或自定义 first-boot 逻辑创建。
- `systemd-sysusers` 文档明确它“只用于系统用户和组，不适合创建普通人类用户”；`u` 行虽能写 shell 字段，但创建的是禁用系统账户。因此**不要用 sysusers 创建 irish 的交互登录用户**。
- 推荐：
  1. 镜像内只提供 `/usr/bin/irish`、`/etc/shells` 中的条目和静态配置；
  2. 安装/首次启动 provisioning 创建主用户：
     ```sh
     useradd -m -s /usr/bin/irish iris
     # 若 /home 在 Fedora bootc 上是 /var/home 的符号链接，home 实际落在 /var/home/iris
     loginctl enable-linger iris
     ```
  3. root 登录 shell 也设为 `/usr/bin/irish`；另建一个 `-s /bin/bash` 的 `wheel` 用户 `iris-admin` 作为 break-glass（现行 `provision.sh` 如此）；
  4. 已有用户用 `usermod -s /usr/bin/irish iris`，并确认 `/etc/shells` 有对应项。
- `/etc/shells` 可在镜像构建时追加（`grep -qx ... || echo ... >> /etc/shells`），但它是 `/etc` 机器本地状态；如果机器已本地修改过该文件，升级可能不覆盖，应在 provisioning 时幂等检查。
- `/etc/passwd` 如果在镜像构建时创建固定用户，必须接受 `/etc` 合并语义和 UID 固定风险；更干净的是首次启动 provisioning。

---

## 5. irisOS 镜像与部署草案

### 5.1 Containerfile 草案【建议，未构建验证】

```dockerfile
# irisOS 草案：基于 Fedora bootc；实际 tag 请固定 digest
FROM quay.io/fedora/fedora-bootc:45

# 基础 full 镜像已包含 bootc、kernel、systemd、NetworkManager、podman；
# 按需确认并安装 sshd 等组件。
RUN dnf -y install podman openssh-server \
    && dnf clean all

# 不要在构建期执行 podman pull/build：bootc 文档明确指出嵌套 OCI whiteout 问题
# 二进制应在与 base 匹配的 Fedora 构建阶段或 nix devShell 中产出后 COPY
COPY dist/irish /usr/bin/irish
COPY dist/khala /usr/bin/khala
# 以下待 infer / skill / toolbox 实现后加入
# COPY dist/infer /usr/bin/infer
# COPY dist/skill /usr/bin/skill
# COPY dist/toolbox /usr/bin/toolbox
RUN chmod 0755 /usr/bin/irish /usr/bin/khala

# 静态配置放 /usr，机器本地配置放 /etc，数据放 /var
COPY iris/config.toml /usr/share/iris/config.toml

# 系统单元与用户单元
COPY systemd/system/iris-infer.service /usr/lib/systemd/system/
COPY systemd/system/iris-kargs.service /usr/lib/systemd/system/
COPY systemd/user/iris-khala.service /usr/lib/systemd/user/
COPY systemd/user/iris-skill.service /usr/lib/systemd/user/
COPY containers/systemd/ /usr/share/containers/systemd/users/

# 系统用户（仅系统服务；人类 iris 用户在首次启动 provisioning 创建）
COPY sysusers/iris-infer.conf /usr/lib/sysusers.d/
COPY tmpfiles/iris.conf /usr/lib/tmpfiles.d/

# 内核参数：只放非敏感模型配置
COPY kargs/10-iris.toml /usr/lib/bootc/kargs.d/10-iris.toml

# 让 irish 成为合法登录 shell；保留 bash/sh 供 break-glass 和脚本使用
RUN grep -qx '/usr/bin/irish' /etc/shells || echo '/usr/bin/irish' >> /etc/shells

# 构建期只能 enable，不能 start
RUN systemctl enable iris-infer.service iris-kargs.service
# 用户单元在首次启动 provisioning 时 systemctl --user enable，或由 user preset 处理

RUN bootc container lint
```

### 5.2 首次启动 provisioning 草案【建议】

1. 创建主用户并设置默认 shell：`useradd -m -s /usr/bin/irish iris`；`loginctl enable-linger iris`；创建 break-glass 管理员用户（`-s /bin/bash -G wheel`）；现行还通过 `usermod -s /usr/bin/irish root` 把 root 登录 shell 也改为 irish。
2. 启用用户服务：`systemctl --user enable --now iris-skill.service iris-khala.service iris-toolbox.service`；若使用用户级 Quadlet，确认 `podman.socket` 已启用。
3. 注入 API key 到 `/var/lib/iris/credstore/iris-infer-api-key`（`systemd-creds encrypt`），`systemctl restart iris-infer.service`。
4. 【历史草案，已废弃】原计划用 kargs 选模型/端点；现行实现取消 cmdline 与配置文件，配置写在各 systemd 单元的 `Environment=`（见 `irisos/README.md` 与 `docs/design/config.md`）。
5. 验证：`bootc status`、`bootc container lint`、`systemctl status iris-infer iris-kargs`、`journalctl -u iris-infer -b`、`systemctl --user status iris-khala iris-skill`、`loginctl show-user iris -p Linger`、`getent passwd iris`、`ls -Z /usr/bin/irish /etc/shells`，以及 `ssh iris@host true`、`ssh -t iris@host`、`scp` 回归测试。

### 5.3 主要风险

| 风险 | 影响 | 应对 |
| --- | --- | --- |
| 直接把当前 irish 设为 shell（历史风险） | SSH 非交互、scp/sftp、su、sudo、脚本全面失败；配置缺失时无法登录 | 当时建议先加分发器/wrapper；现行实现已 shell 化（brush）并支持 `-c`/脚本/非 TTY，`iris` 与 `root` 都是 irish，`iris-admin` 保留 `/bin/bash` 作为 break-glass |
| API key 写入 kernel cmdline | 本机任意用户可读、进入 BLS/日志/镜像层，长期泄露 | 禁止；只走 systemd credentials 或密钥服务；只给 infer |
| 当前代码直接调用模型 | irish/khala 各自需要 API key，无法做密钥隔离 | 目标改造：infer 持密钥，khala/irish 走 A2A/MCP |
| `/etc` 与 `/etc/passwd` 合并 | 构建期创建的 iris 用户可能无法随镜像更新、UID 漂移；rollback 可能回退 `/etc` 改动 | 人类用户在 provisioning 创建；系统用户用 sysusers/DynamicUser；密钥放 `/var` |
| rootless toolbox + linger | 未开 linger 时 toolbox 不随系统启动；缺 subuid/subgid 或 cgroup v2 时 Podman 失败 | provisioning 执行 `loginctl enable-linger`；构建时不要嵌套拉镜像；首次启动检查 `podman info` |
| 构建期 `podman pull` | OCI whiteout 嵌套导致镜像/更新异常 | 按 bootc 文档避免；运行时首次拉取或 Quadlet `.image` 管理 digest |
| 二进制 glibc 不匹配 | 宿主编译产物在 bootc base 上无法启动 | 在与 base 一致的 Fedora 构建阶段/容器内编译，或使用受控静态链接方案 |
| cmdline 长度/转义 | 配置截断、参数解析失败、条件匹配失败 | 只放短小非敏感值；限制字符集；明确优先级；用独立解析器并测试 |
| kargs `loader-entries` 版本依赖 | 旧 ostree 无该命令，无法按来源修改 kargs | 先确认 base 的 ostree 版本；安装时用 `--karg` 更通用 |
| systemd user/system 权限边界 | infer 系统服务无法直接访问用户 `$XDG_RUNTIME_DIR` 的 socket；跨 manager 依赖不可用 | 明确 A2A 传输（Unix socket/TCP）、用户/组权限；必要时调整服务归属 |
| SELinux 自定义路径 | `/opt` 或自建目录可能被标成 `default_t`，服务无法访问/连接 | 二进制放 `/usr/bin`；配置/数据用标准路径或 `semanage fcontext`；不要 `chcon` |
| TPM/credential 重装与升级 | 重装需重新注入密钥；换机无法解密 | 记录密钥注入流程；考虑密钥服务/离线恢复；不要把密钥烤进镜像 |
| 自动更新与 rollback 冲突 | 自动更新 timer 可能把手动 rollback 覆盖 | 明确更新策略；测试 `bootc upgrade --download-only`/`--from-downloaded`/`rollback` |

### 5.4 待确认问题

1. **单用户还是多租户**：irisOS 是单主用户 appliance 还是多用户 OS？这决定 `infer`/`toolbox` 是系统服务还是用户服务；如果 `infer` 的 boxes 需要调用 `toolbox`，两者必须能访问同一个 rootless podman/sandbox 命名空间，当前“infer 系统服务 + toolbox 用户服务”不能直接互通。
2. **base 发行版与架构**：Fedora bootc 45、CentOS Stream 9/10 还是 AlmaLinux？目标架构（x86_64/arm64）影响 kernel cmdline 上限和可用 systemd 版本。
3. **密钥注入与轮换**：目标机器是否有 TPM2？密钥由安装器、cloud-init、首次启动脚本还是外部密钥服务注入？谁有权轮换/吊销？是否需要多 provider 密钥？
4. **cmdline 配置协议与优先级**：`irisos.*` 的键名、支持字段（是否支持命名 provider）、与 `/etc/iris/config.toml` 和 `IRIS_*` 环境变量的优先级；机器覆盖是安装时 `--karg` 还是装后 `loader-entries`；如何避免镜像内置键和机器覆盖重复。
5. **服务通信与鉴权**：A2A 使用 Unix socket 还是 loopback TCP？若是 loopback，如何保证多用户下只有授权用户可连（token/credential/防火墙）？`skill` 是否只读系统 skill 目录还是必须读用户目录？
6. **irish 作为 shell 的边界**：是否接受 `irish` 对 `-c`/非 TTY 委托给 bash？还是要求真正实现一个 shell？`--print` 与登录 shell 的关系、TUI 退出后的行为、无模型配置时是否回退 bash、哪些用户允许使用 bash。
7. **更新与回滚策略**：是否启用自动 `bootc-fetch-apply-updates.timer`？`/etc` 是否保持持久（还是 transient）？rollback 后 `/etc/shells`、用户 shell 的变化如何验收？
8. **当前代码改造顺序**：先做 `core` 的 cmdline 配置源与 credential 文件读取，还是先做 infer/A2A 拆分？在 infer 完成前，当前 `irish`/`khala` 直连模型如何安全地拿到密钥。

---

## 主要来源

**官方文档**

- bootc 构建、文件系统、kargs、用户、密钥、安装、升级、SELinux：
  - https://bootc.dev/bootc/building/bootc-building-images.7.html
  - https://bootc.dev/bootc/bootc-filesystem.7.html
  - https://bootc.dev/bootc/building/bootc-kernel-arguments.7.html
  - https://bootc.dev/bootc/building/bootc-users-and-groups.7.html
  - https://bootc.dev/bootc/building/bootc-secrets.7.html
  - https://bootc.dev/bootc/bootc-installation.7.html
  - https://bootc.dev/bootc/bootc-upgrades.7.html
  - https://bootc.dev/bootc/bootc-compatible-images.7.html
  - https://bootc.dev/bootc/man/bootc-rollback.8.html
  - https://bootc.dev/bootc/man/bootc-loader-entries-set-options-for-source.8.html
- Fedora/CentOS bootc base 与派生镜像：
  - https://fedora.gitlab.io/bootc/docs/bootc/base-images/
  - https://fedora.gitlab.io/bootc/docs/bootc/building-containers/
- Linux 内核命令行参数：https://docs.kernel.org/admin-guide/kernel-parameters.html
- systemd：kernel-command-line、systemd.unit、systemd.exec、systemd-creds、systemd.system-credentials、loginctl、sysusers.d、systemd.socket（freedesktop.org man 页面）
- Podman Quadlet：https://docs.podman.io/en/latest/markdown/podman-systemd.unit.5.html
- 登录/shell 行为：sshd(8)、passwd(5)、shells(5)、su(1)、agetty(8)、useradd(8)

**本机代码与文件**

- `crates/core/src/config.rs`
- `crates/irish/src/main.rs`、`crates/irish/src/tui/mod.rs`
- `crates/khala/src/main.rs`、`crates/khala/src/daemon/mod.rs`、`crates/khala/src/daemon/registry.rs`
- `~/Coding/iRIS/智瞳/deploy/Containerfile`、`README.md`、`quadlet/iris-*.container`、`quadlet/iris.pod`
- `~/Coding/a2a_gateway/quadlet/*.container`、`scripts/install.sh`

**未验证项**：本次没有构建 bootc 镜像、没有在 bootc VM/真实 systemd 上运行服务、没有执行 `bootc install/upgrade/rollback`、没有编译或运行修改后的 irish/khala；所有 systemd unit、Containerfile、kargs 解析和 shell 分发均为草案，需在 Fedora bootc 测试机上验证后再固化。
