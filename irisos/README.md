# irisOS 部署与镜像打包

本目录存放 irisOS 的部署文件：Fedora bootc 45 基础镜像的 `Containerfile`、systemd 系统/用户单元、sysusers/tmpfiles 与首次启动 provisioning 脚本。

irisOS 用 systemd 把各进程编排在一起：每个 crate 一个进程、一个单元。部署配置的唯一来源是仓库根的 `irisos.toml`（字段全集见 `irisos.example.toml`）；`provision.sh` 用 `irisos/render-config.py` 把它渲染成各服务的 systemd drop-in（`/etc/systemd/.../10-config.conf`）与 `irish` 的 `/etc/profile.d/60-iris-irish.sh`，进程本身仍然只从环境变量读配置。完整变量表见 [`docs/design/config.md`](../docs/design/config.md)。

依据：`docs/research/overview.md` 的 2026-12-15 决策记录与 `docs/research/irisos.md` 的详细草案/风险。

当前状态（重要）：

- 这些部署文件已做静态校验；镜像构建与 `bootc container lint` 在容器里做过（见下）；
  **已用宿主 rootful podman + `bootc-image-builder` 产出 qcow2 并用纯 qemu 起动真 bootc
  系统验证过**（见 `irisos/bootc-verify/` 与下方 2026-12-17 记录）。
- 工作区已实现 `core`、`infer`、`skill`、`boxes`、`khala` 与 shell 化的 `irish`（brush）。
- 2026-12-15 验证：`podman build -f irisos/Containerfile -t localhost/irisos:dev irisos/`
  成功（`bootc container lint` 11 通过 / 3 警告）。`bootc-image-builder` 在当前
  toolbx 里跑不了（需 rootful podman，而 rootful podman 需要 session D-Bus），
  所以改用 Fedora Cloud 45 镜像在 libvirt（`qemu:///session`，user 网络）起 VM，
  cloud-init 拉取二进制与配置、跑 `provision.sh`：provision 返回 0，
  `iris-infer` 与 `iris-skill`/`iris-khala`/`iris-boxes` 四个服务 active，
  `/.well-known/agent-card.json`（默认卡片 `iris`）返回正常，`iris` 的登录 shell 是
  `/usr/bin/irish` 且 `irish -c` 可用。
- 2026-12-17 bootc 真机验证：宿主 rootful podman 构建 `localhost/irisos:dev` →
  `quay.io/centos-bootc/bootc-image-builder:latest`（`--local --type qcow2 --rootfs xfs`）
  转 qcow2 → 纯 qemu（不经 libvirt，hostfwd 2225/18082）起动 → `verify.sh` 得
  `PASS=62 FAIL=0 INFO=5`：provision 返回 0、四服务 active、UDS/对外 HTTP A2A、
  `/cards` 增删改查与重启持久、boxes 跨 UID 注入、`irish -c`、宿主侧 hostfwd 复验；
  另在真机（SELinux enforcing）里跑通两个真实 Podman 集成测试
  （`IRIS_BOXES_TEST_PODMAN=1`，镜像 `quay.io/fedora/fedora-minimal:42`）。入口：
  `irisos/bootc-verify/`。真机抓到并修掉：主用户在加入 `iris-services` 前已起的
  `user@<uid>` 拿不到新附加组，用户服务绑套接字 `Permission denied`（`provision.sh`
  现在无条件重起 `user@<uid>.service`）；boxes 真实 Podman 测试原先硬设
  `selinux_relabel=false` 在 enforcing 宿主上容器读不了 bind 挂的工作目录。
- 2026-12-16 再验证：用真实模型端点（OpenAI 兼容 + SSE）跑通推理链路——
  JSON-RPC `SendMessage` 与 `irish -p '你好'` 都返回了模型回答。跨 UID 通道
  用共享目录 `/run/iris/sockets`（3775 setgid+sticky）与 `iris-services` 组，
  套接字权限 0660。
- 镜像、仓库、内核 cmdline 中都不包含任何密钥。密钥只通过 systemd credentials 交给 `iris-infer.service`。

## 1. 目录与安装位置

| 仓库路径 | 镜像内路径 | 说明 |
| --- | --- | --- |
| `irisos/Containerfile` | - | Fedora bootc 45 派生镜像定义；构建上下文为 `irisos/` |
| `irisos/vm-verify/*` | -（宿主机运行，不进镜像） | 云镜像路线的纯 qemu 本机验证机工具链（stage/serve/launch/run 与 cloud-init 模板），见 §12 与 [`irisos/vm-verify/README.md`](vm-verify/README.md) |
| `irisos/bootc-verify/*` | -（宿主机运行，不进镜像） | bootc 真机验证工具链（rootful podman + bootc-image-builder 转 qcow2 + 纯 qemu + SSH 驱动），见 §12 与 [`irisos/bootc-verify/README.md`](bootc-verify/README.md) |
| `irisos/dist/*`（构建时生成，不入库） | `/usr/bin/{irish,khala,infer,skill,boxes}` | 五个服务/工具二进制 |
| `irisos/dist/boxes-image.tar`（构建时生成，不入库） | `/usr/share/iris/boxes/sandbox-image.tar` | boxes 沙箱镜像的 docker-archive（固定 digest 的 `quay.io/fedora/fedora-minimal:42`），运行时导入不访网络，见 §3.4 |
| `irisos/systemd/system/iris-infer.service` | `/usr/lib/systemd/system/iris-infer.service` | 系统服务；唯一持有 provider API key |
| `irisos/systemd/user/iris-skill.service` | `/usr/lib/systemd/user/iris-skill.service` | 用户服务（`systemd --user`） |
| `irisos/systemd/user/iris-khala.service` | `/usr/lib/systemd/user/iris-khala.service` | 用户服务（`systemd --user`） |
| `irisos/systemd/user/iris-boxes.service` | `/usr/lib/systemd/user/iris-boxes.service` | 用户服务；依赖用户级 rootless `podman.socket` |
| `irisos/sysusers/iris.conf` | `/usr/lib/sysusers.d/iris.conf` | 系统用户 `iris-infer` 与共享组 `iris-services`（不创建人类用户） |
| `irisos/tmpfiles/iris.conf` | `/usr/lib/tmpfiles.d/iris.conf` | `/var/lib/iris`、`/var/lib/iris/credstore` 与跨 UID 共享目录 `/run/iris/sockets`（3775 setgid+sticky，属组 `iris-services`，组可写但只有属主/root 能删改别人的套接字）；节点目录 `khala-nodes` 不在这里声明（属主是首次启动才创建的主用户），由 `provision.sh` 的 `ensure_khala_node_socket_dir` 创建为 `<primary>:iris-services` 2710 |
| `irisos/provision.sh` | `/usr/libexec/irisos/provision.sh` | 首次启动 provisioning（不自动执行，手动以 root 运行；把 irisos.toml 渲染成 systemd 配置） |
| `irisos/render-config.py` | `/usr/libexec/irisos/render-config.py` | 把 `irisos.toml` 渲染成各单元 `10-config.conf` 与 irish profile 脚本 |
| `irisos.toml`（仓库根，gitignore） | `/usr/libexec/irisos/irisos.toml`（构建时剥离 `api_key`） | 部署配置唯一来源；`provision.sh` 落盘到 `/etc/irisos/irisos.toml` 时是 `0600` |

## 2. 关键设计决定

- **基础镜像**：Fedora bootc 45，`Containerfile` 默认固定为 2026-12-16 的 manifest list digest `quay.io/fedora/fedora-bootc@sha256:7801f7580f8bbd44c2bddfd4c00cc7d3e69302318190135291c394cf026e99d4`，并且构建期用 `RUN` 拒绝非 `@sha256:` 形式的 `BASE_IMAGE`（可用 `--build-arg BASE_IMAGE=...@sha256:<digest>` 换新 digest）。
- **服务形态**：二进制直接放 `/usr/bin`，随 OS 镜像原子升级/回滚，不在构建期嵌套 `podman pull/build`。`infer` 是系统服务；`skill`、`khala`、`boxes` 是主用户 `iris` 的 `systemd --user` 服务（配合 linger）；`irish` 不是常驻服务，而是登录 shell。
- **自带沙箱镜像**：boxes 的租户容器镜像随镜像出厂：构建脚本在宿主机把固定 digest 的 `quay.io/fedora/fedora-minimal:42` 导出成 docker-archive，`Containerfile` 只 `COPY` 它到 `/usr/share/iris/boxes/sandbox-image.tar`；`iris-boxes.service` 默认 `IRIS_BOXES__IMAGE` 与 `IRIS_BOXES__IMAGE_ARCHIVE`，boxes 本地缺镜像时先从归档导入，不访外网（`allow_image_pull` 默认 `false`）。用户可用 `[boxes].image` / `image_archive` 覆盖，见 §3.4。
- **配置来源是 `irisos.toml`，运行时仍是环境变量**：每个 crate 仍只读自己的 `IRIS_<CRATE>__<键>` 环境变量；`irisos.toml` 由 `irisos/render-config.py` 翻译成 systemd drop-in（模块默认值仍写在单元 `Environment=` 里，drop-in 覆盖它）。uid 可以用符号 `"root"`/`"primary"`/`"breakglass"`/`"infer"`，渲染时按本机实际 uid 替换。`provider.api_key` 永远不会写进生成的 drop-in 或镜像，只用于本地测试 VM 注入和 `provision.sh --api-key-file`；`providers.*.api_key` 明确报错（多 provider 多密钥未实现），命名 provider 名字只能小写 `[a-z0-9_-]+`（模型引用写小写如 `fast/模型名`）。改配置 = 改 `irisos.toml` 后重跑 `provision.sh --config-file <path>`（或重烘镜像）。完整变量表见 [`docs/design/config.md`](../docs/design/config.md)。
- **本机 A2A 入口**：`infer` 的默认入口是本机 UDS `/run/iris/sockets/infer.sock`（0660，共享组 `iris-services`），免鉴权。`irish`（默认）、`khala`（`IRIS_KHALA__A2A__SOCKET`）与任何本机程序都走它。对外 HTTP 入口默认关闭，可在 `irisos.toml` 的 `[infer.http]` 里显式开启（需要 Bearer token 文件，见 §4.1）；不开启时唯一常驻密钥是 provider API key。
- **密钥隔离**：只有 `iris-infer.service` 持有上游 provider API key（infer 只接受 HTTP MCP 服务，不启动子进程；其他服务/客户端不配置该密钥），通过 systemd encrypted credential 注入：`LoadCredentialEncrypted=iris-infer-api-key:/var/lib/iris/credstore/iris-infer-api-key`，并设 `Environment=IRIS_API_KEY_FILE=%d/iris-infer-api-key`。密文放 `/var/lib/iris/credstore/`（0600 root:root；`/var` 不随 rollback 回滚）。`irish`、`khala`、`skill`、`boxes` 都不持有 provider key；它们之间的本机 A2A 也不需要任何 token（见上一条）。
- **默认 shell**：`iris` 与 `root` 的登录 shell 都是 `/usr/bin/irish`（含串口登录），且 `/etc/shells` 包含它；break-glass 管理员 `iris-admin` 保留 `/bin/bash` 作为退路。按决策，`irish` 必须自身 shell 化并兼容登录 shell，**不使用 bash 分发包装器**。
- **人类用户不进镜像**：`iris` 与 `iris-admin` 由首次启动 `provision.sh` 创建（避免 `/etc/passwd` 合并/UID 漂移）；系统用户 `iris-infer` 用 `sysusers.d`（静态系统用户，便于稳定 UID 与 `/var/lib/iris-infer` 持久状态，未用 `DynamicUser=`）；`iris-infer.service` 的 `StateDirectory=/var/lib/iris-infer` 由 systemd 管理（不设未使用的 `RuntimeDirectory=`）。
- **bootc 约定**：镜像构建期只 `systemctl enable iris-infer.service`（以及 `sshd.service`），不 `start`；用户单元在 provisioning 中启用；最后执行 `bootc container lint`；不在构建期 `chcon`（SELinux 标签由 bootc 按策略生成）。不设 `iris-kargs.service` oneshot 服务，也不再用内核启动参数传配置（配置来自 `irisos.toml`）。

## 3. 构建镜像

### 3.1 准备二进制

项目规则要求先进入 nix devShell 构建（devShell 已包含 `cargo`、`python3`、`skopeo`、`jq`；`systemd-tmpfiles` 不在 devShell 里，需要时用宿主机或 `nix shell nixpkgs#systemd`）：

```sh
nix develop
# 需要从网上下载 crates 时才指定代理（环境里已有 http_proxy 时自动沿用）：
# NIX_ENV_PROXY=http://127.0.0.1:7890 nix develop
cargo build --release --locked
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
- 本地测试 VM（纯 qemu 验证机）：`irisos/vm-verify/launch.sh` 把剥离 `api_key` 的 `vm-config.toml`、由 `VM_API_KEY_FILE` 指定的真实 key 文件（写成 `vm-api-key.txt`）与随机 HTTP token 经宿主 `serve.py` 送进 VM（均不入库）；VM 里的 `provision.sh --config-file /root/irisos.toml` 先安装无密钥副本，再渲染所有 systemd drop-in，并用 `systemd-creds encrypt` 注入 key。完整步骤见 [`irisos/vm-verify/README.md`](vm-verify/README.md) 与 §12。
- 没有 `irisos.toml` 时 `provision.sh` 退回单元内置默认配置；镜像构建则在 `COPY dist/irisos.toml` 这一步要求先由构建 skill 生成。密钥不进 git、镜像、staging 包或二进制。

**glibc/架构风险**：nix devShell 产出的动态链接二进制使用 nix 的 glibc/动态库，可能无法在 Fedora bootc 45 上运行。`Containerfile` 在改解释器的同一个 `RUN` 里临时 `dnf install patchelf`，按构建容器架构（`uname -m`）把五个二进制的解释器与 RPATH 改回系统路径（x86_64 用 `/lib64/ld-linux-x86-64.so.2`，aarch64 用 `/lib64/ld-linux-aarch64.so.1`，其他架构构建直接报错；RPATH 统一 `/lib64:/usr/lib64`），然后立即 `dnf remove -y patchelf` 并清理缓存，最终镜像不包含 patchelf（2026-12-16 在 Fedora 45 容器里验证 x86_64 可运行）。

### 3.2 固定 base digest 并构建

推荐直接使用 skill（用户只需提供 `irisos.toml`）：

```sh
bash .agents/skills/irisos-build/scripts/build.sh
# 可选：TAG=irisos:dev BASE_IMAGE=quay.io/fedora/fedora-bootc@sha256:<digest>
```

脚本会校验 `irisos.toml`、生成无密钥的 `irisos/dist/irisos.toml`、构建并安装五个二进制、准备沙箱镜像归档 `irisos/dist/boxes-image.tar`（见 §3.4），再执行 `podman build`。其它可选环境变量：`IRISOS_SKIP_CARGO=1`、`IRISOS_SKIP_PODMAN=1`、`IRISOS_SKIP_SANDBOX_IMAGE=1`（跳过沙箱镜像归档）、`IRISOS_SANDBOX_IMAGE`/`IRISOS_SANDBOX_IMAGE_DIGEST`（换沙箱镜像，见 §3.4）。`Containerfile` 默认已固定为 digest
`quay.io/fedora/fedora-bootc@sha256:7801f7580f8bbd44c2bddfd4c00cc7d3e69302318190135291c394cf026e99d4`
（2026-12-16 的 Fedora bootc 45 manifest list；构建期会拒绝非 digest 的 `BASE_IMAGE`）。要刷新 base，先查新 digest：

```sh
skopeo inspect docker://quay.io/fedora/fedora-bootc:45 | jq -r .Digest
# 把上面的 digest 代入，下面只是示例：
#   quay.io/fedora/fedora-bootc@sha256:<digest>

python3 irisos/render-config.py --config irisos.toml --strip-secrets irisos/dist/irisos.toml
podman build -f irisos/Containerfile -t irisos:dev irisos/
# 或换新 digest：
podman build -f irisos/Containerfile \
  --build-arg BASE_IMAGE=quay.io/fedora/fedora-bootc@sha256:<digest> \
  -t irisos:dev irisos/
```

`skopeo`/`jq` 在 nix devShell 里已提供；devShell 默认不导出代理，需要取包时用 `NIX_ENV_PROXY=http://127.0.0.1:7890 nix develop`（环境里已有 `http_proxy`/`https_proxy` 时自动沿用）。

`Containerfile` 最后会运行 `bootc container lint`。构建与 lint 曾在容器里执行过（见下节与「校验与未验证项」）；bootc 主机的安装与启动未验证。

### 3.3 安装

用 `bootc install`（`to-filesystem` / `to-disk` 等子命令，具体参数以目标机上 `bootc install --help` 为准）或 `bootc-image-builder` 安装镜像。不要在 `Containerfile` 构建期嵌套 Podman 拉取/构建镜像。

首次启动后，通过控制台或安装器注入的 root SSH 公钥登录（root 登录 shell 是 `/usr/bin/irish`；镜像没有内置密码或 SSH 密钥），运行首次启动 provisioning：

```sh
sudo /usr/libexec/irisos/provision.sh
```

也可以在仓库里直接运行 `sudo ./irisos/provision.sh`；脚本幂等，可重复执行。

### 3.4 自带沙箱镜像（离线 boxes 沙箱镜像）

契约：**沙箱镜像随 irisOS 镜像出厂，运行时 boxes 不访外网**。

- 选定的沙箱镜像：`quay.io/fedora/fedora-minimal:42`（`sh`、`setsid`、`sleep infinity` 可用，体积远小于 debian 系），固定 digest `sha256:09a2061e2cfb85ac8e7fa7f2234d0ace6ad4f2b7dfdf0f257c90405e4f07577d`（2026-12-17 用 `podman image inspect quay.io/fedora/fedora-minimal:42 --format '{{index .RepoDigests 0}}'` 查得，即该 tag 当前指向的 digest）。
- 构建期：`.agents/skills/irisos-build/scripts/build.sh` 在 `cargo build` 之后、`podman build` 之前把该镜像导出成 docker-archive `irisos/dist/boxes-image.tar`；文件已存在就复用，否则用 `skopeo copy docker://<仓库>@<digest> docker-archive:<path>:<仓库:tag>`（不写本地 podman 存储、不需 root；skopeo 不接受源里同时带 tag 与 digest），没有 skopeo 时回退为 `podman pull <仓库@digest>` + `podman tag` + `podman save --format docker-archive`。归档的 `RepoTags` 里带着 `quay.io/fedora/fedora-minimal:42`（只写 digest 引用导出的归档 tag 为空，`podman load` 后 boxes 按 `IRIS_BOXES__IMAGE` 会找不到镜像）。`IRISOS_SKIP_SANDBOX_IMAGE=1` 跳过，`IRISOS_SANDBOX_IMAGE`/`IRISOS_SANDBOX_IMAGE_DIGEST` 换镜像。
- 镜像内：`Containerfile` 把它 `COPY dist/boxes-image.tar /usr/share/iris/boxes/sandbox-image.tar`（上下文是 `irisos/`，与其它 `COPY dist/*` 一致），权限 0644，rootless 的 `iris` 可读可 `podman load`。
- 运行时：`iris-boxes.service` 默认 `Environment=IRIS_BOXES__IMAGE=quay.io/fedora/fedora-minimal:42` 与 `Environment=IRIS_BOXES__IMAGE_ARCHIVE=/usr/share/iris/boxes/sandbox-image.tar`（只带路径，不访问网络）；boxes 本地缺镜像时先从归档导入，`IRIS_BOXES__ALLOW_IMAGE_PULL` 默认 `false`，所以不会拉取。
- 换镜像：同时改 `IRISOS_SANDBOX_IMAGE`（镜像名）与 `IRISOS_SANDBOX_IMAGE_DIGEST`（`sha256:...`）或 `build.sh` 里的常量（查新 digest 用 `podman image inspect quay.io/fedora/fedora-minimal:42 --format '{{index .RepoDigests 0}}'` 或 `skopeo inspect docker://... | jq -r .Digest`），删掉旧 `irisos/dist/boxes-image.tar` 后重跑 `build.sh`，并同步 `[boxes].image` / `image_archive` 与 `iris-boxes.service` 的默认值（`image` 必须等于归档里打进去的 tag）。换归档：把 `[boxes].image_archive` 指向另一个 docker-archive（如镜像里的其它路径或宿主机路径）；置空则不导入归档，只按 `allow_image_pull` 决定能否拉取。

## 4. 首次启动 provisioning

> **首次启动在注入凭证前，`iris-infer.service` 会因 `LoadCredentialEncrypted` 找不到密文而启动失败**（systemd 按启动限制重试后停止，不会损坏系统）。先运行 `provision.sh` 并按 §6 注入 provider API key（`--api-key-file` 或交互输入），脚本会加密写入凭证并 `systemctl restart iris-infer.service`，之后 infer 就能正常 active；注入前不要反复手动重启 infer。

`provision.sh` 以 root 在已启动的 irisOS 上运行，执行：

1. 确保 `/etc/shells` 包含 `/usr/bin/irish`。
2. 应用 `systemd-sysusers`，确认系统用户 `iris-infer` 与共享组 `iris-services`（把 `iris-infer` 与主用户 `iris` 加入该组），创建共享套接字目录 `/run/iris/sockets`（root:iris-services，3775 setgid+sticky，见 §4.2），并创建/修正 `/var/lib/iris`（0755 root:root）与 `/var/lib/iris/credstore`（0700 root:root）；节点目录 `/run/iris/sockets/khala-nodes` 也由脚本建为 `<primary>:iris-services` 2710。
3. 创建/修正主用户 `iris`（`useradd -m -s /usr/bin/irish iris`；已存在则确保 shell 为 `/usr/bin/irish`），创建主用户 `~/.agents` 目录（用户单元 `ProtectSystem=strict` 的 `ReadWritePaths`），并确保 `/etc/subuid`、`/etc/subgid` 有 rootless Podman 需要的范围（Fedora 的 `useradd` 默认自动分配；脚本会检查并在缺失时用 `usermod --add-subuids/--add-subgids` 兜底）。
4. 创建/修正 break-glass 管理员 `iris-admin`（shell `/bin/bash`，加入 `wheel` 组，作为退路）；root 的登录 shell 也设为 `/usr/bin/irish`。
5. 可选安装 SSH 公钥（`--ssh-key-file`）。
6. 删掉旧版（bearer token 接线）留下的文件：`/etc/iris/a2a-token`、`/etc/iris/a2a.env`、`/etc/iris/boxes.env`、`/etc/profile.d/iris-a2a.sh`、`/var/lib/iris/credstore/iris-infer-client-iris`（存在才删，幂等）。
7. 如果有 `irisos.toml`：把无密钥副本保存到 `/etc/irisos/irisos.toml`，用 `/usr/libexec/irisos/render-config.py` 按本机实际 uid 渲染 `/etc/systemd/system/iris-infer.service.d/10-config.conf`、`/etc/systemd/user/iris-{boxes,skill,khala}.service.d/10-config.conf` 与 `/etc/profile.d/60-iris-irish.sh`；同时写 `10-user-manager.conf`（依赖 `user@<uid>.service`）；如果源配置里填了 `provider.api_key`，用它写 systemd 加密凭证（不落明文、不打印）。
8. 生成 khala 写端点凭据文件：若 `irisos.toml` 的 `[khala].write_token_file` 配了路径，在该文件不存在时用 `/dev/urandom` 生成 32 字节随机 token 的十六进制串，属主主用户、权限 0600（不覆盖已有文件、不打印 token 内容）；已有文件只修正属主/权限（`0400` 保留，其余收到 `0600`），空文件或非普通文件只告警。没配置就跳过，写端点保持不鉴权。路径从已安装的 `/etc/irisos/irisos.toml` 读取（与渲染器同一来源，不解析 systemd drop-in），`~` 按主用户家目录展开；早于用户服务启动，避免 `iris-khala.service` 因读不到 token 启动失败。
9. 在 `systemctl --user enable --now` 之前完成用户 drop-in（若使用 `irisos.toml` 则第 7 步已写 `10-config.conf`，详见 §4.1）。
10. 开启 `loginctl enable-linger iris`，**重起 `user@<uid>.service`**（主用户在之前可能已被加入 `iris-services` 前启动的用户管理器不会自动拿新附加组，用户服务绑 `/run/iris/sockets` 会 `Permission denied`），以 `iris` 执行 `systemctl --user daemon-reload`（读到第 7 步渲染的 drop-in），然后启用 `podman.socket`、`iris-skill.service`、`iris-khala.service`、`iris-boxes.service` 并立即启动。
11. 注入 API key：如果 `--api-key-file` 未提供且 credstore 已有密文则保留并重启 `iris-infer.service`；否则在交互终端提示输入（不回显）或提示手动命令；成功写入后 `chmod 0600` 并重启 `iris-infer.service`（此时第 7 步的 drop-in 已 reload）。
12. 最后打印验收命令。

注意：首次启动时如果还没有注入凭证，`iris-infer.service` 会因 `LoadCredentialEncrypted` 找不到密文而启动失败（systemd 会按启动限制重试后停止）；`provision.sh` 写入密文并 `systemctl restart` 后再正常启动（详见本节开头的提示）。`iris-infer` 的加固含 `UMask=0077`、`RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK`（保留上游模型网关与 DNS 需要的地址族）、`SystemCallFilter=@system-service` 与 `MemoryDenyWriteExecute=yes`；`iris-skill`/`iris-khala` 用户单元用 `ProtectSystem=strict` 加 `ReadWritePaths=-%h/.agents`（及共享套接字目录），需写入 `/home/<主用户>/.agents` 之外的技能根时在 drop-in 里补充 `ReadWritePaths`。旧版 A2A token 与 `/etc/profile.d/iris-a2a.sh` 在第 6 步被删；现在唯一生成的 `/etc/profile.d` 文件是第 7 步的 `60-iris-irish.sh`（只含 `IRIS_IRISH__*` 配置，不含密钥）。写端点 token 不进 profile/drop-in，只存在 `[khala].write_token_file` 指向的文件里（第 8 步按需生成，0600 属主主用户）。

选项：

| 选项 | 作用 |
| --- | --- |
| `--config-file <path>` | 安装并应用 `irisos.toml`（剥离 `api_key` 后保存到 `/etc/irisos/irisos.toml`，渲染各单元 drop-in 与 irish profile 脚本）。不给时若已有 `/etc/irisos/irisos.toml` 或镜像内置了 `/usr/libexec/irisos/irisos.toml` 则自动使用。 |
| `--api-key-file <path>` | 从文件读取 provider API key（去行尾 CR/LF），用 `systemd-creds encrypt --name=iris-infer-api-key - ...` 加密写入 `/var/lib/iris/credstore/iris-infer-api-key`，并重启 `iris-infer.service`。再次提供即轮换。 |
| `--ssh-key-file <path>` | 把 OpenSSH 公钥（可多行）幂等写入 `iris` 与 `iris-admin` 的 `~/.ssh/authorized_keys`（0600，`restorecon` 如可用）。 |
| `-h`, `--help` | 显示帮助。 |

环境变量可覆盖 `PRIMARY_USER`（默认 `iris`）、`BREAKGLASS_USER`（默认 `iris-admin`）、`IRIS_SUBID_START`（默认 `524288`）、`IRIS_SUBID_COUNT`（默认 `65536`）。

`[khala].write_token_file` 没配就不启用写端点鉴权；配了则由第 8 步生成 token 文件。轮换 token：替换或删除该文件（保持普通文件、0600/0400、属主主用户）后重跑 provision 或重启 `iris-khala.service`。

脚本不设置任何用户密码；登录前请用 `passwd iris` / `passwd iris-admin` 设置密码，或用 `--ssh-key-file` 安装公钥。不要用 `bash -x` 运行脚本，避免泄露密钥。

### 4.1 本机 UDS 入口与 uid 授权（配置渲染）

`infer` 默认只在本机 Unix socket `/run/iris/sockets/infer.sock`（0660，共享组 `iris-services`，见 §4.2）上服务，不做鉴权；`irish` 与 `khala` 默认都走这个 socket（`IRIS_IRISH__A2A__SOCKET` / `IRIS_KHALA__A2A__SOCKET`）。

对外 HTTP 入口是可选的、默认关闭：在 `irisos.toml` 的 `[infer.http]` 里设 `listen`（如 `127.0.0.1:8080`）与 `token_file` 才开；开启后除 `/healthz` 外每个路由（A2A 卡片/jsonrpc 与 `/cards`）都要 `Authorization: Bearer <token>`，token 文件缺失或为空则 infer 启动报错。token 文件不能进仓库，由管理员放在宿主机 `/var/lib/iris-infer/`（0600 属主机 `iris-infer`）或做成 systemd 加密凭证（如 `%d/iris-infer-http-token`）。`[infer.http.boxes]` 可指定对外 HTTP 请求未带 `iris.mcp` 时自动注入的 boxes 工具（默认 `/run/iris/sockets/boxes.sock` 与租户 `iris`）。

**配置来源**是 `irisos.toml`：`provision.sh` 调用 `render-config.py` 生成 drop-in，uid 每次从系统解析，不写死：

| 位置 | 内容 | 谁读 |
| --- | --- | --- |
| `/etc/systemd/system/iris-infer.service.d/10-user-manager.conf` | `After=`/`Wants=` `user@<uid>.service`，让 infer 依赖主用户的用户管理器 | systemd PID 1 |
| `/etc/systemd/system/iris-infer.service.d/10-config.conf` | 从 `irisos.toml` 渲染的 infer/provider/agents/default_mcp 配置 | `iris-infer.service` |
| `/etc/systemd/user/iris-{boxes,skill,khala}.service.d/10-config.conf` | 从 `irisos.toml` 对应段落渲染的配置（boxes 的 `IRIS_BOXES__TENANTS`、skill roots、khala A2A 与可选的 `IRIS_KHALA__WRITE_TOKEN_FILE` 路径等） | 三个用户服务 |
| `/etc/profile.d/60-iris-irish.sh` | 从 `irisos.toml` 的 `[irish]` 渲染的 `IRIS_IRISH__*` export | 登录 shell（`irish`） |
| `/etc/irisos/irisos.toml` | 无 `api_key` 的配置副本（`provision.sh` 从镜像内置副本或 `--config-file` 安装，`0600`） | `render-config.py` 的输入 |

- `IRIS_BOXES__TENANTS` 的 `uids` 可写数字或符号（`"root"`/`"primary"`/`"breakglass"`/`"infer"`），渲染时替换成本机实际 uid；infer 不再有客户端 uid 白名单。租户 id 按 boxes 规则校验；**省略 `[boxes.tenants]` 时渲染器注入默认租户 `{<primary_user>:{"uids":[primary,infer]}}`**（boxes 自身默认是 `{}`），显式写空表则渲染成 `{}`。
- 没有 `irisos.toml` 时 provision 只保留旧的 boxes 租户 drop-in（`10-tenants.conf`）；旧 `20-local-client.conf` 会被删除。
- `/etc/iris/*.env` 仍然不使用；旧版 `a2a-token`、`a2a.env`、`boxes.env` 与 `/etc/profile.d/iris-a2a.sh` 会被 provision 删掉（当前唯一的 profile.d 文件是从 `irisos.toml` 生成的 `60-iris-irish.sh`）。
- 常驻密钥只有两类（见 §6）：provider API key（`LoadCredentialEncrypted` 注入 `iris-infer.service`）与可选的 khala 写端点 token（只存在 `[khala].write_token_file` 指向的 0600/0400 文件里，由 provision 第 8 步按需生成，不进镜像、drop-in 或环境变量值）。`irisos.toml` 里的 `provider.api_key` 只用于本地测试 VM，不会进入生成的 drop-in、无密钥副本或镜像；`[khala].write_token_file` 渲染的只是文件路径，`khala.write_token_file` 的空值直接省略（沿用单元默认、写端点不鉴权）。`infer.default_mcp` 与卡片 `mcp` 里的 `authorization` / `headers` 由 `render-config.py` 直接拒绝（它们会写进镜像与 drop-in）。
- infer 的 UDS 不做鉴权；可选对外 HTTP 入口（默认关闭）用 `[infer.http].token_file` 指向的 Bearer token 文件。boxes 仍按租户 `uids` 校验连接方 uid，换了主用户或 uid 变了重跑 `provision.sh` 重新渲染。
- 镜像构建时临时用 `patchelf`（同一构建层内安装并移除）按架构把 nix 产物的解释器/RPATH 改回系统路径；否则在 Fedora 上因 `/nix/store` 不存在而跑不起来。
- 验收命令的 UDS 请求用镜像已装的 `python3` 发，不依赖 curl。

### 4.2 跨 UID 通道：`/run/iris/sockets` 与 `iris-services` 组

系统级 `iris-infer`（UID `iris-infer`）要用用户级 MCP 服务（UID `iris`），需要一个两者都能通过的目录与共享组：

| 项 | 值 |
| --- | --- |
| 共享组 | `iris-services`（`irisos/sysusers/iris.conf` 创建；`provision.sh` 把 `iris` 与 `iris-infer` 都加入） |
| 共享目录 | `/run/iris/sockets`（`tmpfiles.d` 与 `provision.sh` 创建为 3775 setgid+sticky root:iris-services；组可写才允许组内服务在里面创建自己的套接字，setgid 让新建套接字继承属组 `iris-services`，sticky 阻止同组进程删除/顶替别人的套接字） |
| 套接字权限 | 固定 `0660`；属组由共享目录 `/run/iris/sockets` 的 setgid 继承 `iris-services`。没有 mode/group 配置项 |

各单元里现在只保留路径类配置：

- `iris-infer.service`：`IRIS_INFER__SOCKET=/run/iris/sockets/infer.sock`（本机 A2A 入口，不做鉴权）、`IRIS_INFER__DB`、`IRIS_INFER__CARDS_DB=/var/lib/iris-infer/cards.db`（卡片库，也在 StateDirectory 里）；对外 HTTP 的 `IRIS_INFER__HTTP__*` 默认为空不开。
- `iris-boxes.service`：`IRIS_BOXES__SOCKET_PATH`、`IRIS_BOXES__SOCKET_DIR=/run/iris/sockets`；
- `iris-skill.service`：`IRIS_SKILL__SOCKET`、`IRIS_SKILL__SOCKET_DIR=/run/iris/sockets`；
- `iris-khala.service`：`IRIS_KHALA__SOCKET`、`IRIS_KHALA__SOCKET_DIR=/run/iris/sockets`、
  `IRIS_KHALA__NODE_SOCKET_DIR=/run/iris/sockets/khala-nodes`、`IRIS_KHALA__A2A__SOCKET=/run/iris/sockets/infer.sock`。

跨 UID 的连接权限靠目录/套接字权限：`iris-infer` 直接连 `boxes` / `skill` / `khala` 的 UDS；
`khala-nodes` 目录由 `provision.sh` 的 `ensure_khala_node_socket_dir` 创建（`<primary>:iris-services` 2710，`tmpfiles` 不再声明它，因为主用户在镜像里不存在）；`khala-nodes` 目录 `2710` 组内可穿过但不可列目录。`boxes` 租户授权仍由 `IRIS_BOXES__TENANTS`
（`irisos.toml` 的 `[boxes.tenants.<名>]`）渲染，旧的 `10-tenants.conf` 仅在无配置时兜底。

## 5. 改配置

部署配置的唯一来源是 `irisos.toml`（字段全集示例见 `irisos.example.toml`）。没有启动参数，也不从 `/proc/cmdline` 读取配置。

- **改配置**：编辑 `irisos.toml`（`provider.api_key` 可直接写在里面，provision 会读入内存写入加密凭证，不会落盘或打印），然后重跑：

  ```sh
  sudo /usr/libexec/irisos/provision.sh --config-file /path/to/irisos.toml
  ```

  脚本会重新安装无密钥副本、渲染 `10-config.conf` 与 `60-iris-irish.sh`，并重载/重启 `iris-infer` 与 `iris-boxes/skill/khala` 用户服务。没有 `irisos.toml` 时，旧的 `10-tenants.conf` 仍可兜底 boxes 授权；`20-local-client.conf` 不再生成并会被删除。要永久固化在镜像里，重新用 `.agents/skills/irisos-build` 构建镜像。
- **uid 授权**：在 `irisos.toml` 的 `[boxes.tenants.<名>].uids` 里写数字或符号 uid，重跑 provision 即可；不要手改 `10-config.conf`（下次 provision 会覆盖）。infer 的 UDS 不做鉴权；开启对外 HTTP 时同步在 `[infer.http]` 改监听地址与 token 文件路径。
- **khala 写端点凭据**：在 `irisos.toml` 的 `[khala]` 写 `write_token_file = "~/.config/irisos/khala-write-token"` 后重跑 provision，会渲染 `IRIS_KHALA__WRITE_TOKEN_FILE` 并在文件不存在时生成随机 token（已有文件不覆盖；轮换：替换或删除后重跑 / 重启 `iris-khala.service`）。不配置则写端点不鉴权（向前兼容，启动警告）。
- **`irish` 没有单元**：其配置由 `[irish]` 渲染到 `/etc/profile.d/60-iris-irish.sh`；新登录 shell 生效，或手动 `source` 该文件。
- **不要**把密钥写进单元或生成的 drop-in（见 §6）；`irisos.toml` 里的 `provider.api_key` 只在本地测试 VM 脚本和 provision 加密凭证时使用。
- 变量表见 [`docs/design/config.md`](../docs/design/config.md)。
## 6. 密钥注入与轮换

原则：provider API key 只给 `iris-infer.service`；不进镜像、不进 `Environment=`、不进日志。
infer 的本机 UDS 入口免鉴权（见 §4.1），客户端没有任何 token；可选的对外 HTTP 入口（默认关闭）另需要管理员放置的 Bearer token 文件，也不进镜像。可选的 khala 写端点 token 同样不进镜像、`Environment=` 或日志，只存在 0600/0400 文件里（见 §6.3）。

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
- 当前只有一个 credential `iris-infer-api-key`（本机 UDS 入口免鉴权，见 §4.1；对外 HTTP 默认关闭）。多个命名 provider 各自需要独立密钥的部署方案尚未实现（需要与 infer worker 对齐 credential 名称与配置字段）。
- 不要把密钥放到 `SetCredential=`、`Environment=` 或镜像层。

### 6.3 khala 写端点写凭据

`khala` 的写端点（`<IRIS_KHALA__SOCKET>.write`）可选 Bearer 写凭据：在 `irisos.toml` 的 `[khala]` 里设 `write_token_file`（例如 `~/.config/irisos/khala-write-token`，可写 `~`）后渲染成 `IRIS_KHALA__WRITE_TOKEN_FILE`；文件必须是普通文件（拒绝符号链接/目录）、仅属主可读（0600 或 0400）、非空且不含空白/控制字符，`khala` 以主用户运行所以属主应是主用户。

- `provision.sh` 在该文件不存在时用 `/dev/urandom` 生成随机 token（属主主用户、0600，不覆盖已有文件、不打印内容）；已有文件只修正属主/权限（`0400` 保留）；空文件或非普通文件只告警并计入失败，不自动替换。没有配置 `write_token_file` 就跳过。
- token 不写进镜像、systemd 单元、drop-in、`irisos.toml` 或 `/etc/profile.d`。调用方（或管理员）读文件取得 token，放进 A2A 请求 metadata 的 `iris.mcp[].authorization`（`Bearer <写凭据>`）。
- 轮换：替换或删除该文件（保持普通文件、0600/0400、属主主用户）后重跑 `provision.sh`（删除后会重新生成）并重启 `iris-khala.service`。
- 不配置时写端点不鉴权（向前兼容），`khala serve` 启动打印警告；生产部署应配置，否则拿到读端点的图 id 就能改图。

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
| 验证机（可选） | 在仓库根依次跑 `irisos/vm-verify/stage.sh`、`serve.py`、`launch.sh`，看 `irisos/dist/report.log` | 报告逐条 `PASS:`，末行 `=== ALL DONE ===`（见 §12） |
| bootc 状态 | `bootc status`（或 `bootc status --format=json`） | 当前部署与镜像来源正常；升级/回滚后可看到对应部署 |
| 主用户与 shell | `getent passwd iris iris-admin root` | `iris` 与 `root` 的 shell 均为 `/usr/bin/irish`；`iris-admin` 为 `/bin/bash` |
| 合法 shell | `grep -x /usr/bin/irish /etc/shells` | 输出 `/usr/bin/irish` |
| SELinux 标签 | `ls -lZ /usr/bin/irish /etc/shells /usr/lib/systemd/system/iris-infer.service` | `/usr/bin/irish` 为可执行文件标签（如 `bin_t`）；未被错误标成 `default_t` |
| linger | `loginctl show-user iris -p Linger` | `Linger=yes` |
| infer 服务 | `systemctl status iris-infer.service --no-pager`、`systemctl is-enabled iris-infer.service` | enabled 且 active（密钥与模型配置就绪后；验证机里为 active） |
| infer 日志 | `journalctl -u iris-infer.service -b --no-pager` | 无启动失败；密钥不被打印 |
| 凭证权限 | `ls -ld /var/lib/iris /var/lib/iris/credstore; ls -l /var/lib/iris/credstore/iris-infer-api-key` | 目录 0755/0700 root:root；密文 0600 root:root；credstore 下只有 `iris-infer-api-key`，没有客户端 token 密文 |
| 用户服务 | `runuser -u iris -- env XDG_RUNTIME_DIR=/run/user/$(id -u iris) systemctl --user status podman.socket iris-skill.service iris-khala.service iris-boxes.service --no-pager` | `podman.socket` 与三个用户服务均 active（验证机里均 active） |
| 跨 UID 通道 | `ls -ld /run/iris/sockets; ls -l /run/iris/sockets; getent group iris-services; id iris-infer` | `/run/iris/sockets` 存在且属组 `iris-services`；`infer.sock`/`boxes.sock`/`skill.sock`/`khala.sock` 都在、权限 0660 属组 `iris-services`；`iris` 与 `iris-infer` 都在该组 |
| 本机 A2A（无需 token） | `runuser -u iris -- irish -p '你好'`（默认走 `:` 沙盒智能体；本机用 `irish -p --local '你好'`）、`ls -l /run/iris/sockets/infer.sock` | 不用任何 token 就返回模型回答；`infer.sock` 为 `srw-rw----` |
| 用户日志 | `runuser -u iris -- env XDG_RUNTIME_DIR=/run/user/$(id -u iris) journalctl --user -u iris-khala.service -b --no-pager` | 无启动失败 |
| rootless Podman | `runuser -u iris -- env XDG_RUNTIME_DIR=/run/user/$(id -u iris) podman info` | `rootless=true`、cgroup v2 正常；`/etc/subuid`、`/etc/subgid` 含 `iris` |
| SSH 非交互 | `ssh iris@<主机> true`、`ssh iris@<主机> 'printf ok'` | 均成功且输出 `ok`；退出码正确（例如 `ssh iris@<主机> 'exit 7'; echo $?` 输出 `7`） |
| SSH 交互 | `ssh -t iris@<主机>` | 进入 irish；普通命令作为 shell 命令直接执行，行首 `:` 进沙盒智能体、`::` 进本机智能体 |
| scp/sftp | `scp <本地文件> iris@<主机>:~/ && ssh iris@<主机> 'ls ~'`、`sftp iris@<主机>` | 文件传输正常，sftp 非交互模式可用 |
| break-glass | `ssh iris-admin@<主机>`（或控制台登录）、`sudo -i` | `iris-admin` 得到 bash；`sudo` 正常；`sudo -i` 进入 root 的登录 shell `/usr/bin/irish` |
| su/sudo | `su - iris -c 'echo $SHELL'`、`sudo -i` | 走对应账户的 passwd shell：`iris` 与 `root` 为 `/usr/bin/irish`，`iris-admin` 为 `/bin/bash` |
| 配置 | `systemctl cat iris-infer.service`、`systemctl --user cat iris-khala.service iris-skill.service iris-boxes.service` | 各单元里能看到自己的 `Environment=`（`IRIS_*__*`）与 irisos.toml 渲染的 `10-config.conf`；infer 的 `systemctl cat` 里看得到 `10-user-manager.conf`；没有 `/etc/iris/*.toml` 之类配置文件 |
| khala 写凭据 | `systemctl --user cat iris-khala.service`、`ls -l <write_token_file>` | 配了 `[khala].write_token_file` 时 drop-in 有 `IRIS_KHALA__WRITE_TOKEN_FILE`，对应文件为普通文件、`-rw-------`（或 `-r--------`）且属主为主用户；没配时没有该变量（写端点不鉴权） |
| 旧版文件已清 | `ls /etc/iris /etc/profile.d/iris-a2a.sh /var/lib/iris/credstore/iris-infer-client-iris` | 均不存在（重跑 provision 后）；`systemctl --user show iris-boxes.service -p Environment` 里有 `IRIS_BOXES__TENANTS` |

说明：

- 本机 A2A 只走 UDS（`/run/iris/sockets/infer.sock`，免鉴权、无 token；对外 HTTP 默认关闭）；`irisos.toml` 渲染各服务配置，旧的 `/etc/iris/*.env`、`/etc/profile.d/iris-a2a.sh` 与 `iris-infer-client-iris` 不再生成（重跑 provision 时删除）。
- 各服务已实现，且相关链路已在 Fedora Cloud 45 的纯 qemu 验证机（见 §12）与 **bootc 真机**（`irisos/bootc-verify/`）里验证过；上表涉及 SSH 交互/scp/sftp 的项仍需上机复核。

## 9. 与各服务的对接约定

以下约定写在单元/脚本里；如果对应服务改变实现，需要同步修改这些文件。

### 配置契约

- 每个 crate 一个进程，只从自己的环境变量读配置：`IRIS_<CRATE>__<键>`，层级用双下划线，列表/映射用 JSON 文本。部署配置的唯一来源是仓库根 `irisos.toml`（镜像内是剥离 `api_key` 的副本 `/usr/libexec/irisos/irisos.toml`）；`provision.sh` 用 `render-config.py` 把它渲染成各服务的 `/etc/systemd/.../10-config.conf` 与 irish 的 `/etc/profile.d/60-iris-irish.sh`。没有 cmdline，crate 没有 `--config`。完整变量表见 [`docs/design/config.md`](../docs/design/config.md)。
- 单元里的 `Environment=` 只是模块默认值，`irisos.toml` 渲染的 `10-config.conf` 覆盖它；没有 `irisos.toml` 时只保留 boxes 的兜底 `10-tenants.conf`；`20-local-client.conf` 已删除。
- `Provider::api_key` 顺序：`IRIS_INFER__PROVIDER__API_KEY_FILE` → `IRIS_API_KEY_FILE` → `$CREDENTIALS_DIRECTORY/iris-infer-api-key` → `IRIS_INFER__PROVIDER__API_KEY_ENV` 指名的环境变量。`infer` 单元用 `Environment=IRIS_API_KEY_FILE=%d/iris-infer-api-key`。
- `core::tool::McpServer` 只连接 Streamable HTTP MCP（可经 Unix 域套接字）；`boxes`、`skill`、`khala` 与 irish 本机 shell 服务各自在 UDS 上提供 HTTP MCP。infer 不设 MCP 白名单或入口形状限制，但拒绝 stdio MCP：调用者按请求在 A2A metadata 的 `iris.mcp` 里给 HTTP MCP 服务（`url` + 可选 `socket`）；也可用 `IRIS_INFER__DEFAULT_MCP` 配所有智能体默认加载的 MCP（不能带 `authorization` / `headers`，渲染器直接拒绝）。

### `infer`

- CLI：`infer serve` 常驻；不生成默认配置。
- 运行身份/目录：作为系统用户 `iris-infer` 运行，可写 `/var/lib/iris-infer`（`StateDirectory=`）；不设未使用的 `RuntimeDirectory=`；`HOME=/var/lib/iris-infer`（来自 passwd 记录）；`ProtectHome=yes` 隐藏 `/home`、`/root`、`/run/user`（用户级 socket 必须经 `/run/iris/sockets` 跨 UID 通道）。
- 密钥读取：`IRIS_API_KEY_FILE` 或 `$CREDENTIALS_DIRECTORY/iris-infer-api-key`；单进程独占密钥。
- 配置变量：`IRIS_INFER__SOCKET`（本机 UDS 入口，默认 `/run/iris/sockets/infer.sock`）、`DB`、`CARDS_DB`（卡片库，默认 `~/.local/share/iris/cards.db`）、`AGENTS`（JSON：`id`/`name`/`description`/`version`/`model`/`system_prompt`/`temperature`/`allow_self`/`default`，只在库里缺该 `id` 时作为种子写入）、`DEFAULT_MCP`（JSON，所有智能体默认加载的 MCP 配置）、对外 HTTP 的 `HTTP__LISTEN`/`HTTP__TOKEN_FILE`/`HTTP__PUBLIC_URL`/`HTTP__BOXES__SOCKET`/`HTTP__BOXES__TENANT`、模型提供方 `PROVIDER__*`/`PROVIDERS__<NAME>__*`。至少一个 agent 才能启动。
- 监听与路由：默认只监听本机 Unix 套接字 `IRIS_INFER__SOCKET`（0660、组继承共享目录），不做鉴权，卡片 base 固定 `http://localhost`。`IRIS_INFER__HTTP__LISTEN` 非空时另开对外 HTTP 入口（默认关闭）：与 UDS 共用同一套 A2A 路由（`/healthz`、`/agents/<id>/.well-known/agent-card.json`、`/agents/<id>/jsonrpc`、根卡片 `/.well-known/agent-card.json` 指向 `default` 智能体），除 `/healthz` 外都要 `Authorization: Bearer <token>`（token 来自 `IRIS_INFER__HTTP__TOKEN_FILE`）；卡片可在运行期经 `GET/POST /cards` 与 `GET/PUT/DELETE /cards/{id}` 增删改查（200/201/204/400/404/409）；该入口收到的 `SendMessage`/`SendStreamingMessage` 若顶层 `params.metadata` 没有 `iris.mcp`，自动注入 boxes 的 `McpConfig`（`HTTP__BOXES__SOCKET` 或 `HTTP__BOXES__TENANT` 为空时不注入）。`HTTP__PUBLIC_URL` 空时卡片地址用 `http://<LISTEN>`。
- 自调用默认关闭（`allow_self = false`）；启用时自调用工具经同一 UDS 调用。

- 不设步数/回合数/深度/上下文窗口/单任务超时硬上限；自调用默认关闭（`allow_self = false`）；取消走 `CancelTask`。
- 日志写 stderr 由 journald 收集；收到 SIGTERM 优雅关闭（`TimeoutStopSec=15`）。

### `skill`

- CLI：`skill serve` 常驻，读/写/dangerous 三个 UDS 上各提供 Streamable HTTP MCP（`/mcp`）。不用 `--config`。
- 配置变量：`IRIS_SKILL__SOCKET`（默认 `~/.agents/skill.sock`）、`SOCKET_DIR`、`DB`、`ROOTS`（JSON）、`INCLUDE_NESTED`、`CACHE_TTL_MS`、`PAGE_SIZE`、`READ_ONLY`、`DANGEROUS`，见 [`docs/design/config.md`](../docs/design/config.md)。
- 套接字权限固定 `0660`，跨 UID 时配 `IRIS_SKILL__SOCKET_DIR=/run/iris/sockets`（文件名仍取 `SOCKET` 的文件名）。
- 不使用 socket activation；单元为 `Type=simple`。

### `khala`

- CLI：`khala serve`（单元里给出），读/写控制端点与节点作用域端点都提供 Streamable HTTP MCP（`/mcp`）。
- 配置变量：`IRIS_KHALA__SOCKET`、`DB_DIR`、`SOCKET_DIR`、`NODE_SOCKET_DIR`、`RETRIES`、`WRITE_TOKEN_FILE`（可选的写端点凭据文件路径）、`A2A__SOCKET`（infer 的本机 UDS，默认 `/run/iris/sockets/infer.sock`）。khala 只走 UDS，没有 card_url/bearer 配置。
- 写端点 `<socket>.write`：配置了 `IRIS_KHALA__WRITE_TOKEN_FILE` 就要求每个请求带 `Authorization: Bearer <写凭据>`（缺失或不对返回 401，常量时间比较；文件不可读/为空/权限过宽会让 `khala serve` 启动失败）；没配则不鉴权并在启动时打印警告。token 文件由 `provision.sh` 在缺失时生成（主用户 0600，不覆盖、不打印）。
- 套接字权限固定：控制端点 `0660`，节点目录 `2710`、节点套接字 `0660`；没有 mode/group 配置项。

### `boxes`

- CLI：`boxes serve` 常驻，在 UDS 上提供按租户路径 `/tenants/<tenant>/mcp` 的 Streamable HTTP MCP。
- 配置变量：`IRIS_BOXES__SOCKET_PATH`、`SOCKET_DIR`、`PODMAN_SOCKET`、`IMAGE`、`IMAGE_ARCHIVE`、`SHELL__DEFAULT_TIMEOUT_SECS`、`TENANTS` 等；容器不设资源配额。`TENANTS` 是 JSON（`{"iris":{"uids":[1000,999]}}`），有 `irisos.toml` 时由渲染器写进 `10-config.conf`，无配置时 provision 兜底写 `10-tenants.conf`；省略 `[boxes.tenants]` 时渲染器注入默认租户 `{<primary_user>:{"uids":[primary,infer]}}`（boxes 自身默认 `{}`），显式写空表则渲染成 `{}`。
- 套接字权限固定 `0660`；跨 UID 配 `IRIS_BOXES__SOCKET_DIR=/run/iris/sockets`（文件名仍取 `SOCKET_PATH` 的文件名）；`PODMAN_SOCKET` 缺省由 `XDG_RUNTIME_DIR`/uid 推导。
- 租户授权：`boxes serve` 按连接方的 `SO_PEERCRED` uid 判定能不能访问 URL 路径里的租户，默认只允许运行它的 `iris` 用户；系统级 `infer`（`iris-infer` uid）要访问 `/tenants/iris/mcp`，要把 `iris-infer` 的 uid 写进 `IRIS_BOXES__TENANTS`（列表非空时完全按列表校验，`iris` 自己要显式写上）。
- 依赖用户级 rootless `podman.socket`（`$XDG_RUNTIME_DIR/podman/podman.sock`）；`iris-boxes.service` 用 `Wants=podman.socket`、`After=podman.socket` 声明依赖（没有单独 drop-in），provisioning 另外 `systemctl --user enable --now podman.socket`。
- 需要 user namespace、`newuidmap/newgidmap` 与 subuid/subgid；不要给它加会阻断 rootless Podman 的加固（`NoNewPrivileges=yes`、严格 `ProtectSystem=` 等）。
- 沙箱镜像随镜像烘焙：`iris-boxes.service` 默认 `IRIS_BOXES__IMAGE=quay.io/fedora/fedora-minimal:42`、`IRIS_BOXES__IMAGE_ARCHIVE=/usr/share/iris/boxes/sandbox-image.tar`，boxes 本地缺镜像时先从归档导入，不访外网；不要在 bootc 镜像构建期执行 `podman pull/build`（归档由构建脚本在宿主机导出，见 §3.4）。

### `irish`

- 已 shell 化：外壳内核用 `brush-core` + `brush-builtins` + `brush-interactive`，不 `exec` 回退到 bash（决策明确不接受 bash 分发器）。
- 登录 shell 语义：`argv[0]` 前导 `-` 与 `-l/--login`；`-c 命令 [名字 [参数]]`（`-c` 后第一个非选项是 `$0`，其余是位置参数）；`-lc` 合写；脚本 `irish 脚本 [参数...]`；`-s` 或 stdin 非终端时从标准输入读命令；这些路径只走 shell，不解析 AI 前缀。
- 交互壳：默认命令模式；普通行直接按 shell 命令执行，行首 `:` 走沙盒智能体（带 `boxes` MCP），`::` 走本机智能体（把当前交互 shell 当 MCP 工具给模型，风险更高）；全角半角冒号通用。引导符只有这两种，没有模式切换开关。`-p/--print 问题` 调一次 AI（默认沙盒智能体即 `:` 那侧，`--local` 走 `::` 本机侧），`-h`/`-V`。
- AI 聊天通过本机 UDS 调 `infer`；irish 不跑模型、不持密钥。`IRIS_IRISH__A2A__SOCKET` 默认 `/run/iris/sockets/infer.sock`，只有一份 A2A 配置（没有 sandbox/local URL/token）；其余 `IRIS_IRISH__BOXES__*` 与 `IRIS_IRISH__HOST__SOCKET_DIR` 按需在登录环境里导出。
- 作为登录 shell 时不要求模型/A2A 就绪：普通命令、`ssh host true`、`scp`/`sftp` 不依赖 infer；连不上只在真正提问时报错。
- `iris` 与 `root` 的登录 shell 都是 `/usr/bin/irish`；break-glass 管理员 `iris-admin` 保留 `/bin/bash`。`/etc/shells` 同时保留 `/bin/bash`、`/bin/sh` 与 `/usr/bin/irish`。

## 10. 已知风险与未实现依赖

| 项 | 影响 | 现状/后续 |
| --- | --- | --- |
| 服务已实现，bootc 镜像已启动验证 | 用宿主 rootful podman + `bootc-image-builder` 产出 qcow2，纯 qemu 起动真 bootc 系统跑 `irisos/bootc-verify/verify.sh`：`PASS=62 FAIL=0`（provision、四服务 active、UDS/对外 HTTP A2A、卡片 CRUD 与重启持久、boxes 注入、irish）；云镜像路线的 `irisos/vm-verify/` 也保留 | 代码已落地并有单测；配置由 `irisos.toml` 渲染到 `10-config.conf`（无 `irisos.toml` 时退回单元默值与 boxes 的 `10-tenants.conf`），`provision.sh` 只写 provider API key 密文、`10-user-manager.conf` 与用户级 drop-in |
| `irish` 登录 shell 场景未在 bootc 主机验证 | getty/sshd、scp/sftp、脚本、非 TTY 需上机实测 | 已 shell 化（brush）：普通命令直接执行，行首 `:`/`::` 走 A2A 聊天；纯 qemu 验证机验证过 `irish -c` 与 `irish -p '你好'` |
| 凭证读取已实现 | `Provider::api_key` 按 `api_key_file` → `IRIS_API_KEY_FILE` → `$CREDENTIALS_DIRECTORY/iris-infer-api-key` → `api_key_env` 顺序找密钥 | 已实现并有单测；infer 从 `IRIS_API_KEY_FILE` / `$CREDENTIALS_DIRECTORY/iris-infer-api-key` 读密钥 |
| `khala` 已改为 A2A 交给 infer | 图存储改 SQLite 三库；只需 `IRIS_KHALA__A2A__SOCKET` 走 UDS（无 token） | 已实现并有单测；纯 qemu 验证机用真实模型端点跑过 A2A 链路 |
| `iris-infer` 系统服务与用户级 MCP 端点互通 | `ProtectHome=yes` 隐藏 `/home`、`/root`、`/run/user`，infer 读不到用户家目录与 `$XDG_RUNTIME_DIR` 下的 socket | 已建跨 UID 通道：共享组 `iris-services` + `/run/iris/sockets`（3775 setgid+sticky），各服务单元配 `SOCKET_DIR` 等路径（套接字权限固定 0660、属组由 setgid 目录继承，见 §4.2）；infer 的本机 A2A 入口 `infer.sock` 也在同一目录；工具由调用者在请求 metadata 的 `iris.mcp` 里按请求提供（irish 每轮按引导符给 `boxes` 或当前 shell MCP），智能体配置不挂固定 MCP |
| `/etc/passwd` 与 rollback | 人类用户在 provisioning 创建于 `/etc/passwd`；rollback 可能回退 `/etc` 改动（shell、用户、`/etc/shells`、两个 drop-in 目录 `/etc/systemd/system/iris-infer.service.d/` 与 `/etc/systemd/user/iris-boxes.service.d/`） | `/var` 中的密钥和 linger 不受影响；升级/回滚后重跑 `provision.sh` 并核对。不要在镜像里创建人类用户 |
| 单元配置与升级覆盖 | bootc 升级会原子更新 `/usr` 里的单元文件，直接改过的 `Environment=` 会被新镜像的默认值覆盖 | 机器本地改配置用 `systemctl edit` / `systemctl --user edit` 写 drop-in（在 `/etc` 下，不受 `/usr` 更新覆盖）；升级后核对 `systemctl cat` |
| 二进制 glibc/架构不匹配 | nix devShell 产物在 Fedora bootc 45 上可能无法启动 | `Containerfile` 在改解释器的同一层临时安装 `patchelf`，按构建容器架构（x86_64 或 aarch64）把五个二进制的解释器与 RPATH 改回系统路径（其他架构构建报错）后在同一层移除；2026-12-16 在 Fedora 45 容器里验证 x86_64 可运行；aarch64 与 bootc 主机未验证 |
| systemd credentials 与硬件/重装 | 默认 TPM2+host key 绑定；重装/换机后密文无法解密，需要重新注入；没有自动轮换/密钥服务 | 文档给出注入/轮换流程；无 TPM2 时退化为 `/var/lib/systemd/credential.secret`（root-only）；多 provider 多密钥未实现 |
| `/usr/bin/skill` 名称冲突 | 覆盖 procps-ng 的 `skill(1)` 信号工具；依赖该工具的用户脚本会行为变化 | 按决策二进制名保持 `skill`；README 与 Containerfile 已注明 |
| SELinux | 自定义目录/文件可能标签不对；provision 写的两个 drop-in（`/etc/systemd/...`）、`/var/lib/iris/credstore` 下的密文与 `/run/iris/sockets` 下的套接字标签可能需 `restorecon` | 二进制放 `/usr/bin`，不在构建期 `chcon`；上机验证 `ls -Z` 与 enforcing 模式 |
| rootless Podman 环境 | 缺 subuid/subgid、cgroup v2、用户 namespace 或 `podman.socket` 时 boxes 失败 | `provision.sh` 检查/补齐 subuid/subgid、启动 `user@<uid>.service` 并启用 `podman.socket`；上机用 `podman info` 验证；沙箱镜像随镜像烘焙（§3.4），归档导入与 fedora-minimal 沙箱未在 bootc 主机验证 |
| SSH 初始访问 | 镜像不包含密码/SSH 密钥；root 账户初始无可用凭证 | 通过控制台或安装器注入 root 公钥；provisioning 用 `--ssh-key-file` 或 `passwd`；`sshd` 已在镜像中 enable，主机密钥运行时生成 |
| 自动更新策略 | 是否启用 `bootc-fetch-apply-updates.timer` 未定；自动更新可能影响手动 rollback | 本目录不启用自动更新 timer；由运维决定 |
| 多用户/多租户 | 当前按单主用户 `iris` appliance 设计；infer 的 UDS 不做鉴权，能访问 socket 的本地进程都可用；对外 HTTP 只有单一 Bearer token，不做多用户区分也不自带 TLS | 本机权限靠共享目录 `iris-services` 组的 0660 与目录权限；对外 HTTP 默认关闭，开启时建议只监本机/内网或前置反代做 TLS |
| `/var` 中的凭证与升级 | `/var` 不随镜像更新，镜像里的 `/var` 内容只在首次安装生效；凭证密文不会回滚 | 密文在 `/var/lib/iris/credstore`；tmpfiles 在启动时创建目录 |

## 11. 校验与未验证项

静态校验记录（标「本次重跑」的是文档修订时重新执行过的）：

- 配置来源：仓库根 `irisos.toml`（gitignore）由 `irisos/render-config.py` 校验并渲染为 `/etc/systemd/.../10-config.conf` 与 `/etc/profile.d/60-iris-irish.sh`；镜像里烘焙的是剥离 `api_key` 的副本；没有内核启动参数。渲染器校验租户 id（ASCII 字母数字、`_`、`-`，首字符字母数字，拒 `.`/`/`/空白）、uid 范围（0..=4294967295）、命名 provider 名字（`[a-z0-9_-]+`，无 `__`）、拒绝 `providers.*.api_key` 与 `default_mcp`/卡片 `mcp` 的 `authorization`/`headers`（或 stdio 字段，且需 `url` 或 `socket`）；省略 `[boxes.tenants]` 时注入默认租户；空环境变量时删除对应 drop-in/profile。
- 单元变量对表（本次重跑）：单元与 drop-in 里的 `IRIS_*__*` 以 `docs/design/config.md` 为变量表；infer 的本机 UDS 入口免鉴权，对外 HTTP 入口默认关闭（`IRIS_INFER__HTTP__LISTEN` 为空），不再有 `CLIENTS`/`MCP_COMMANDS`/`MCP_URLS`/`TASK_MCP_COMMANDS` 这类调用方侧配置；各模块不再有 `SOCKET_MODE`/`SOCKET_GROUP`/`NODE_SOCKET_MODE`/`NODE_SOCKET_GROUP` 这类可调项。
- shell（本次重跑）：`bash -n irisos/provision.sh`、`bash -n irisos/vm-verify/{stage,launch,run}.sh` 与 `bash -n .agents/skills/irisos-build/scripts/build.sh` 通过。渲染器、部署文件与验证机脚本静态检查见 `python3 -m unittest discover -s irisos/tests -v`（48 项：`test_render_config.py` 26 项 + `test_deploy_files.py` 8 项 + `test_vm_verify.py` 10 项 + `test_bootc_verify.py` 4 项）。
- khala 写凭据（本次重跑）：`render-config.py` 把 `[khala].write_token_file` 渲染成 `IRIS_KHALA__WRITE_TOKEN_FILE`（空值/纯空白直接省略，非字符串或含控制字符报错；测试覆盖）；`irisos.example.toml` 只有注释化示例，`iris-khala.service` 与 `Containerfile` 不含写凭据变量/值；`provision.sh` 从已安装的 `/etc/irisos/irisos.toml` 读路径（不解析 drop-in），缺失时用 `/dev/urandom` 生成随机 token（主用户 0600，`mv -n` 不覆盖，不打印），已存在时只修正属主/权限；`bash -n` 通过，实机未跑。
- 自带沙箱镜像（§3.4）：`render-config.py` 把 `[boxes].image_archive` 渲染成 `IRIS_BOXES__IMAGE_ARCHIVE`（测试覆盖，`--check` 对 `irisos.example.toml` 通过）；`Containerfile`、`iris-boxes.service`、`build.sh`、`vm-verify/{stage,run}.sh` 的关键字串由测试钉住。归档实体已在本机实测（`skopeo copy` 产出 docker-archive,~127 MiB，`RepoTags` 为 `quay.io/fedora/fedora-minimal:42`，在临时 rootless podman 存储里 `podman load` 后 `podman image exists quay.io/fedora/fedora-minimal:42` 成立）；`podman build` 把归档烤进镜像与 bootc 主机上第一次导入未重跑。
- systemd unit：四单元里的 JSON（`IRIS_INFER__AGENTS`）与渲染出的 `10-config.conf` 由渲染器测试覆盖；`iris-khala.service` 补上了 `IRIS_KHALA__SOCKET` 默认值；`iris-infer.service` 去掉未使用的 `RuntimeDirectory=` 并补充加固项。
- sysusers（本次重跑）：在临时 root 中用 `systemd-sysusers --root=<temp>` 应用 `irisos/sysusers/iris.conf`，退出码 0，创建 `iris-services` 组（验证环境 GID 999）与 `iris-infer` 用户/组（UID/GID 998，home `/var/lib/iris-infer`，`iris-services` 成员包含 `iris-infer`）。
- tmpfiles：`irisos/tmpfiles/iris.conf` 由 `systemd-tmpfiles` 解析并创建 `/var/lib/iris`（0755）与 `/var/lib/iris/credstore`（0700）；`/run/iris/sockets` 行改为 `d /run/iris/sockets 3775 root iris-services -`（setgid + sticky），与 `provision.sh` 对齐：套接字由 `iris` / `iris-infer` 在该目录里自己创建，0755 时绑不上，setgid 让新建套接字属组为 `iris-services`，sticky 阻止同组进程删除/顶替别人的套接字。原来的 `/run/iris/sockets/khala-nodes` 行（属主 `iris`，镜像里不存在）已删除，改由 `provision.sh` 的 `ensure_khala_node_socket_dir` 创建。本次环境仍无 `systemd-tmpfiles`，未用工具复核，待上机用 `ls -ld /run/iris/sockets /run/iris/sockets/khala-nodes` 复核。
- Containerfile：人工核对指令序列、COPY 源路径、enable 与 lint 顺序；没有用容器构建器解析或执行。本次删掉了 `config/irisos.toml` 与 `kargs/10-iris.toml` 的 COPY/安装，剩下的 COPY 源（`dist/*`、`dist/boxes-image.tar`、`render-config.py`、`dist/irisos.toml`、四个单元、`sysusers/iris.conf`、`tmpfiles/iris.conf`、`provision.sh`）都由构建 skill 或仓库提供（`dist/irisos.toml` 与 `dist/boxes-image.tar` 需先运行 skill 生成）。`BASE_IMAGE` 默认改成固定 digest 且构建期拒绝非 `@sha256:` 形式；`patchelf` 改为与改解释器同一个 `RUN` 里临时安装并在同一层移除；验收命令改用镜像已装的 `python3`（不再依赖 curl）。

明确未验证（不能声称已验证）：

- bootc 升级/回滚（`bootc upgrade`/`bootc rollback` 需要镜像仓库）；启动与 provisioning 已在 bootc 真机验过（见上面 2026-12-17）。
- `systemd-creds` 在真实 TPM2/host key 上的行为、`StateDirectory` 创建、`systemd-sysusers`/`tmpfiles` 在 bootc 主机上的实际行为（静态与临时 root 验证见上）。
- 真实模型 key 下的端到端推理（占位 key 在提供方鉴权处失败）；SSH 交互/scp/sftp 与 getty 下的 `irish` 登录壳；真实 Podman 的 boxes 路径已跑通两个集成测试（`IRIS_BOXES_TEST_PODMAN=1`）。
- 没有在 bootc 主机的 aarch64 上验证 `irisos/dist/` 的二进制（x86_64 已验）。

## 12. 本机端到端验证：纯 qemu 验证机

本仓库自带 `irisos/vm-verify/`，用纯 `qemu-system-x86_64`（叠加盘 + cloud-init NoCloud + qemu user 网络，不经过 libvirt）起一台临时 Fedora Cloud 45 验证机，自动跑 provision 与端到端断言。完整步骤、环境变量与逐项说明见 [`irisos/vm-verify/README.md`](vm-verify/README.md)。

它验证什么：

- staging 包解包后 `provision.sh` 返回 0（`PROVISION_RC=0`）；`/etc/irisos/irisos.toml` 为 0600 且不含 `api_key`；
- `/run/iris/sockets` 为 3775（setgid+sticky）、属组 `iris-services`，四个套接字属组与 0660；
- 系统服务 `iris-infer`、用户级 `podman.socket` 与 `iris-skill`/`iris-khala`/`iris-boxes` 均 active；
- 沙箱镜像归档 `/usr/share/iris/boxes/sandbox-image.tar` 存在且大小合理（≥ 10 MiB），`iris-boxes` 进程环境含 `IRIS_BOXES__IMAGE_ARCHIVE`，且以 `iris` 身份 `podman load -i` 后本地有 `quay.io/fedora/fedora-minimal:42`（只用镜像里的文件，不访外网）；
- UDS 入口的 `/healthz`、根 agent-card、A2A；对外 HTTP 的 401 鉴权、Bearer token、`/cards` 增删改查（200/201/204/400/409）、卡片更新同步到 A2A agent-card、重启后卡片持久化；
- `irish -c` 与 `irish -p`、`sshd` active。

它不做什么：

- 不验证 bootc 升级/回滚（启动与 provisioning 由 `irisos/bootc-verify/` 验证）；不验证 SSH 交互/scp/sftp 与 getty 下的登录壳；
- 模型调用可能因测试占位 key 或上游不可达失败，这类项在报告里标为 `INFO` 而不是 `FAIL`。

### bootc 真机镜像验证（`irisos/bootc-verify/`）

`irisos/vm-verify/` 验的是「把 staging 装进通用云镜像」；`irisos/bootc-verify/` 验的是**真
bootc 镜像**：`to-qcow2.sh`（宿主 rootful podman + `bootc-image-builder` 注入用户与
SSH 公钥）→ `launch-qemu.sh`（纯 qemu，hostfwd 2225→22、18082→8080）→ `verify.sh`（SSH
驱动 `guest-check.sh` + 宿主侧 HTTP 复验，报告 `irisos/dist/bootc-verify/report.log`）。
完整参数与已知限制见 [`irisos/bootc-verify/README.md`](bootc-verify/README.md)。

`irisos/vm-verify/` 快速用法（完整参数见工具链自己的 README）：

```sh
bash irisos/vm-verify/stage.sh
python3 irisos/vm-verify/serve.py --port 8001 --report irisos/dist/report.log
# 另开一个终端：
bash irisos/vm-verify/launch.sh
tail -f irisos/dist/report.log
# 收尾：
kill "$(cat irisos/dist/vm-verify/qemu.pid)"
```

注意：**不要用 libvirt session 域**（`qemu:///session`）来跑验证机。libvirt session 域会与用户正在使用的虚拟机共用同一个 `virtqemud`，空闲超时会停掉该会话下的所有域（包括正在使用的 Windows 虚拟机）。`irisos/vm-verify/launch.sh` 只用纯 `qemu-system-x86_64`，不依赖 libvirt，也不碰已有 libvirt 域；端口 `VM_SSH_PORT`/`VM_HTTP_PORT`/`VM_SERVE_PORT` 等都能用环境变量改。

## 13. 参考

- 决策记录：`docs/research/overview.md`
- irisOS 调研与风险：`docs/research/irisos.md`
- 其他相关调研：`docs/research/infer-a2a.md`、`docs/research/irish.md`、`docs/research/skill.md`、`docs/research/toolbox.md`、`docs/research/khala.md`
- bootc 文档：<https://bootc.dev/bootc/building/bootc-users-and-groups.7.html>、<https://bootc.dev/bootc/building/bootc-building-images.7.html>、<https://bootc.dev/bootc/bootc-filesystem.7.html>
- systemd：`systemd.exec(5)`、`systemd-creds(1)`、`sysusers.d(5)`、`tmpfiles.d(5)`、`systemd.unit(5)`
